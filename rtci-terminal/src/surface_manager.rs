//! Mainframe-authoritative semantic UI surface registry and cross-terminal handoff manager.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::TerminalError;
use crate::protocol::{ControlMessage, HandoffMode, SurfaceId, TerminalId, UiMessage};
use crate::ui::{Surface, diff_surface};

/// Outbound protocol messages emitted by [`SurfaceManager::handoff`].
#[derive(Debug, Clone, PartialEq)]
pub struct HandoffOutcome {
    /// UI mount/unmount messages to transmit on `rtci-terminal/ui`.
    pub ui_messages: Vec<(TerminalId, UiMessage)>,
    /// Optional handoff notice to transmit on `rtci-terminal/control` to the source terminal.
    pub control_notice: Option<(TerminalId, ControlMessage)>,
}

/// Authoritative registry of semantic UI [`Surface`] trees and their terminal mounts.
///
/// Surfaces live on the mainframe independently of any single terminal's connection lifecycle.
/// Disconnecting a terminal removes its mount entries without destroying the underlying surface,
/// and updating a surface emits minimal [`crate::ui::UiPatch`] diffs only to terminals where that
/// surface is currently mounted.
#[derive(Debug, Default, Clone)]
pub struct SurfaceManager {
    surfaces: BTreeMap<SurfaceId, Surface>,
    mounts: BTreeMap<SurfaceId, BTreeSet<TerminalId>>,
}

impl SurfaceManager {
    /// Creates an empty surface manager.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a validated surface without mounting it on any terminal yet.
    pub fn register(&mut self, surface: Surface) -> Result<(), TerminalError> {
        surface.validate()?;
        let id = surface.id.clone();
        self.surfaces.insert(id.clone(), surface);
        self.mounts.entry(id).or_default();
        Ok(())
    }

    /// Registers a validated surface and mounts it on `terminal_id`, returning the initial
    /// [`UiMessage::SurfaceMount`].
    pub fn register_and_mount(
        &mut self,
        surface: Surface,
        terminal_id: &TerminalId,
    ) -> Result<UiMessage, TerminalError> {
        let id = surface.id.clone();
        self.register(surface)?;
        self.mount(&id, terminal_id)
    }

    /// Mounts an already-registered surface onto `terminal_id` and returns the full
    /// [`UiMessage::SurfaceMount`] snapshot.
    pub fn mount(
        &mut self,
        surface_id: &SurfaceId,
        terminal_id: &TerminalId,
    ) -> Result<UiMessage, TerminalError> {
        let surface = self
            .surfaces
            .get(surface_id)
            .ok_or_else(|| TerminalError::UnknownSurface(surface_id.clone()))?
            .clone();
        self.mounts
            .entry(surface_id.clone())
            .or_default()
            .insert(terminal_id.clone());
        Ok(UiMessage::SurfaceMount { surface })
    }

    /// Replaces a registered surface with `next`, computing a minimal [`crate::ui::UiPatch`] and
    /// returning outbound [`UiMessage::SurfacePatch`] messages for every terminal currently
    /// mounting it.
    ///
    /// If `next.revision <= previous.revision`, the revision is automatically incremented by 1 so
    /// patches remain strictly monotonic. If nothing changed, an empty vector is returned.
    pub fn update(
        &mut self,
        mut next: Surface,
    ) -> Result<Vec<(TerminalId, UiMessage)>, TerminalError> {
        next.validate()?;
        let id = next.id.clone();
        let prev = self
            .surfaces
            .get(&id)
            .ok_or_else(|| TerminalError::UnknownSurface(id.clone()))?;

        if next.revision <= prev.revision {
            next.revision = prev.revision.saturating_add(1);
        }

        let patch = diff_surface(prev, &next);
        if patch.ops.is_empty() {
            return Ok(Vec::new());
        }

        self.surfaces.insert(id.clone(), next);
        let msg = UiMessage::SurfacePatch { patch };
        let recipients = self
            .mounts
            .get(&id)
            .into_iter()
            .flat_map(|set| set.iter())
            .map(|tid| (tid.clone(), msg.clone()))
            .collect();
        Ok(recipients)
    }

    /// Unmounts `surface_id` from `terminal_id` if currently mounted.
    pub fn unmount(
        &mut self,
        surface_id: &SurfaceId,
        terminal_id: &TerminalId,
        reason: impl Into<String>,
    ) -> Result<Option<UiMessage>, TerminalError> {
        if !self.surfaces.contains_key(surface_id) {
            return Err(TerminalError::UnknownSurface(surface_id.clone()));
        }
        let removed = self
            .mounts
            .get_mut(surface_id)
            .is_some_and(|set| set.remove(terminal_id));
        if removed {
            Ok(Some(UiMessage::SurfaceUnmount {
                surface_id: surface_id.clone(),
                reason: reason.into(),
            }))
        } else {
            Ok(None)
        }
    }

    /// Migrates (`HandoffMode::Move`) or mirrors (`HandoffMode::Mirror`) `surface_id` to
    /// `to_terminal`.
    ///
    /// When `from_terminal` is provided and differs from `to_terminal`:
    /// - `Move` unmounts the surface from `from_terminal` and emits a [`ControlMessage::HandoffNotice`]
    ///   so the source terminal can render a *"Pull back"* pill.
    /// - `Mirror` keeps the surface mounted on `from_terminal` and emits a
    ///   [`ControlMessage::HandoffNotice`] informing it that live updates are mirrored.
    pub fn handoff(
        &mut self,
        surface_id: &SurfaceId,
        from_terminal: Option<&TerminalId>,
        to_terminal: &TerminalId,
        to_display_name: impl Into<String>,
        mode: HandoffMode,
    ) -> Result<HandoffOutcome, TerminalError> {
        if !self.surfaces.contains_key(surface_id) {
            return Err(TerminalError::UnknownSurface(surface_id.clone()));
        }

        let mut ui_messages = Vec::new();
        let mut control_notice = None;
        let display_name = to_display_name.into();

        if let Some(src) = from_terminal
            && src != to_terminal
        {
            if mode == HandoffMode::Move
                && let Some(unmount_msg) = self.unmount(surface_id, src, "handed_off")?
            {
                ui_messages.push((src.clone(), unmount_msg));
            }
            control_notice = Some((
                src.clone(),
                ControlMessage::HandoffNotice {
                    surface_id: surface_id.clone(),
                    to_terminal: to_terminal.clone(),
                    to_display_name: display_name,
                    mode,
                },
            ));
        }

        let mount_msg = self.mount(surface_id, to_terminal)?;
        ui_messages.push((to_terminal.clone(), mount_msg));

        Ok(HandoffOutcome {
            ui_messages,
            control_notice,
        })
    }

    /// Removes `terminal_id` from all mount sets without deleting any surfaces.
    pub fn remove_terminal(&mut self, terminal_id: &TerminalId) {
        for mounted in self.mounts.values_mut() {
            mounted.remove(terminal_id);
        }
    }

    /// Deletes a surface completely, returning [`UiMessage::SurfaceUnmount`] for every terminal
    /// that had it mounted.
    pub fn remove_surface(
        &mut self,
        surface_id: &SurfaceId,
        reason: impl Into<String>,
    ) -> Result<Vec<(TerminalId, UiMessage)>, TerminalError> {
        if self.surfaces.remove(surface_id).is_none() {
            return Err(TerminalError::UnknownSurface(surface_id.clone()));
        }
        let reason = reason.into();
        let recipients = self
            .mounts
            .remove(surface_id)
            .unwrap_or_default()
            .into_iter()
            .map(|tid| {
                (
                    tid,
                    UiMessage::SurfaceUnmount {
                        surface_id: surface_id.clone(),
                        reason: reason.clone(),
                    },
                )
            })
            .collect();
        Ok(recipients)
    }

    /// Returns a reference to a registered surface by id.
    #[must_use]
    pub fn surface(&self, surface_id: &SurfaceId) -> Option<&Surface> {
        self.surfaces.get(surface_id)
    }

    /// Iterates over all registered surfaces in deterministic id order.
    pub fn surfaces(&self) -> impl Iterator<Item = &Surface> {
        self.surfaces.values()
    }

    /// Returns all terminals currently mounting `surface_id` in deterministic order.
    #[must_use]
    pub fn mounted_terminals(&self, surface_id: &SurfaceId) -> Vec<TerminalId> {
        self.mounts
            .get(surface_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Returns all surfaces currently mounted on `terminal_id` in deterministic order.
    #[must_use]
    pub fn terminal_surfaces(&self, terminal_id: &TerminalId) -> Vec<SurfaceId> {
        self.mounts
            .iter()
            .filter(|(_, set)| set.contains(terminal_id))
            .map(|(sid, _)| sid.clone())
            .collect()
    }
}
