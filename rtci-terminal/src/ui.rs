//! Declarative, theme-independent Semantic UI tree, validation, and incremental diff/patch engine.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::error::TerminalError;
use crate::protocol::{AssistantState, NodeId, SurfaceId, TrustTier};

/// Maximum nesting depth permitted in a [`Surface`] tree.
pub const MAX_TREE_DEPTH: usize = 16;

/// Maximum total nodes permitted in a single [`Surface`] tree.
pub const MAX_TREE_NODES: usize = 256;

/// High-level functional domain of a surface (used by skins for iconography & color semantics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceDomain {
    /// General home overview.
    Home,
    /// Network and mainframe diagnostics.
    Network,
    /// Audio/video media playback.
    Media,
    /// HVAC / thermostat / climate control.
    Climate,
    /// Locks, cameras, alarms, and authentication.
    Security,
    /// Conversational AI assistant workspace.
    Assistant,
    /// Remote desktop / virtual monitor streaming (`rtci-access` / XR).
    Desktop,
}

/// Abstract layout hint adapted locally by each terminal form factor and skin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutHint {
    /// Multi-card dashboard grid.
    Dashboard,
    /// Navigation rail + detail pane.
    Split,
    /// Single focused control or card.
    Focus,
    /// Edge-to-edge HUD video surface.
    FullscreenHud,
    /// Ultra-compact glanceable card (smart glasses / watch).
    Glanceable,
}

/// Group container stacking axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    /// Horizontal row (wrapping on narrow screens).
    Horizontal,
    /// Vertical column.
    Vertical,
}

/// Semantic visual emphasis (never a raw hex color).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticTone {
    /// Healthy / online / nominal.
    Ok,
    /// Active / selected / engaged.
    Active,
    /// Caution / degraded.
    Warn,
    /// Error / alert / unlocked high-risk state.
    Critical,
    /// Secondary / inactive.
    Muted,
}

/// Directional trend hint for numeric metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trend {
    /// Increasing.
    Up,
    /// Steady.
    Flat,
    /// Decreasing.
    Down,
}

/// Semantic intent of an action button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionIntent {
    /// Standard action.
    Primary,
    /// Secondary / auxiliary action.
    Secondary,
    /// Destructive or high-privilege action.
    Danger,
}

/// Aspect ratio hint for an embedded WebRTC [`SemanticNode::VideoSlot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AspectHint {
    /// 16:9 widescreen.
    Wide16x9,
    /// 4:3 classic.
    Classic4x3,
    /// 1:1 square (e.g., AI "Face" HUD).
    Square,
    /// Fill available space.
    Fill,
}

/// Navigation item inside [`SemanticNode::Nav`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavItem {
    /// Item identifier emitted when selected.
    pub id: String,
    /// Display label.
    pub label: String,
    /// Optional domain hint.
    pub domain: Option<SurfaceDomain>,
}

/// Single conversation entry inside [`SemanticNode::Transcript`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    /// Speaker role (`"user"` or `"assistant"`).
    pub role: String,
    /// Message text.
    pub text: String,
}

/// Typed value submitted when a user interacts with a semantic control.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionValue {
    /// Button press with no extra payload.
    Trigger,
    /// Toggle or lock boolean target (`true` = on/locked, `false` = off/unlocked).
    Bool {
        /// Target boolean value.
        value: bool,
    },
    /// Continuous slider value.
    Number {
        /// Target numeric value.
        value: f64,
    },
    /// Selection identifier (e.g., `Nav` item selection).
    Select {
        /// Selected item identifier.
        id: String,
    },
    /// Free-form text command submitted from a terminal.
    Text {
        /// Submitted text.
        text: String,
    },
}

/// Declarative, theme-independent semantic UI node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SemanticNode {
    /// Structural container grouping child nodes.
    Group {
        /// Unique node identifier.
        id: NodeId,
        /// Optional section header.
        title: Option<String>,
        /// Stacking axis.
        direction: Axis,
        /// Nested child nodes.
        children: Vec<SemanticNode>,
    },
    /// Domain navigation rail / tabs.
    Nav {
        /// Unique node identifier.
        id: NodeId,
        /// Selectable navigation items.
        items: Vec<NavItem>,
        /// Currently active item identifier.
        active_id: String,
    },
    /// Compact status indicator pill.
    StatusBadge {
        /// Unique node identifier.
        id: NodeId,
        /// Short status label.
        label: String,
        /// Semantic tone.
        tone: SemanticTone,
    },
    /// Single headline KPI / sensor readout.
    Metric {
        /// Unique node identifier.
        id: NodeId,
        /// Metric label.
        label: String,
        /// Formatted value (e.g., `"72°F"`, `"842"`).
        value: String,
        /// Optional unit label (e.g., `"Mbps"`, `"ms"`).
        unit: Option<String>,
        /// Optional directional trend.
        trend: Option<Trend>,
    },
    /// Lightweight bar / sparkline series (e.g., network throughput or power draw).
    SparkBar {
        /// Unique node identifier.
        id: NodeId,
        /// Series label.
        label: String,
        /// Normalized or raw sample points (capped at 64 samples).
        samples: Vec<f32>,
        /// Optional unit label.
        unit: Option<String>,
    },
    /// Binary on/off switch (e.g., lights, relays).
    Toggle {
        /// Unique node identifier.
        id: NodeId,
        /// Control label.
        label: String,
        /// Current switch state.
        checked: bool,
        /// Minimum trust tier required to toggle.
        min_trust: TrustTier,
    },
    /// Continuous range control (e.g., thermostat setpoint, dimmer level).
    Slider {
        /// Unique node identifier.
        id: NodeId,
        /// Control label.
        label: String,
        /// Minimum allowed value.
        min: f64,
        /// Maximum allowed value.
        max: f64,
        /// Increment step size.
        step: f64,
        /// Current value.
        value: f64,
        /// Display unit (e.g., `"°F"`, `"%"`).
        unit: String,
        /// Minimum trust tier required to adjust.
        min_trust: TrustTier,
    },
    /// High-privilege physical lock actuator (unlock defaults to `HardwareStepUp`).
    LockControl {
        /// Unique node identifier.
        id: NodeId,
        /// Lock label (e.g., `"Front Door"`).
        label: String,
        /// `true` when locked, `false` when unlocked.
        locked: bool,
        /// Minimum trust tier required to unlock.
        unlock_min_trust: TrustTier,
    },
    /// Explicit action button.
    Button {
        /// Unique node identifier.
        id: NodeId,
        /// Button label.
        label: String,
        /// Visual intent hint.
        intent: ActionIntent,
        /// Minimum trust tier required to invoke.
        min_trust: TrustTier,
    },
    /// Embedded live WebRTC video HUD / camera / virtual desktop slot.
    VideoSlot {
        /// Unique node identifier.
        id: NodeId,
        /// Media track identifier or label matching the attached `rtci` video track.
        track_id: String,
        /// Optional caption.
        label: Option<String>,
        /// Aspect ratio hint.
        aspect: AspectHint,
        /// Whether pointer/touch events inside this slot forward over `input`.
        interactive_input: bool,
    },
    /// Live voice assistant transcript & turn-state indicator.
    Transcript {
        /// Unique node identifier.
        id: NodeId,
        /// Recent conversation entries (bounded by mainframe).
        entries: Vec<TranscriptEntry>,
        /// Current assistant turn state.
        agent_state: AssistantState,
    },
}

impl SemanticNode {
    /// Returns the unique [`NodeId`] of this node.
    #[must_use]
    pub fn id(&self) -> &NodeId {
        match self {
            Self::Group { id, .. }
            | Self::Nav { id, .. }
            | Self::StatusBadge { id, .. }
            | Self::Metric { id, .. }
            | Self::SparkBar { id, .. }
            | Self::Toggle { id, .. }
            | Self::Slider { id, .. }
            | Self::LockControl { id, .. }
            | Self::Button { id, .. }
            | Self::VideoSlot { id, .. }
            | Self::Transcript { id, .. } => id,
        }
    }

    /// Returns the minimum [`TrustTier`] required to invoke an action on this node, if interactive.
    #[must_use]
    pub fn required_trust_for_action(&self, value: &ActionValue) -> Option<TrustTier> {
        match self {
            Self::Toggle { min_trust, .. }
            | Self::Slider { min_trust, .. }
            | Self::Button { min_trust, .. } => Some(*min_trust),
            Self::LockControl {
                unlock_min_trust, ..
            } => match value {
                // Locking is allowed at ContinuousPresence; unlocking enforces `unlock_min_trust`.
                ActionValue::Bool { value: true } => Some(TrustTier::ContinuousPresence),
                _ => Some(*unlock_min_trust),
            },
            Self::Nav { .. } => Some(TrustTier::Ambient),
            _ => None,
        }
    }

    /// Looks up a descendant node (or self) by `node_id`.
    #[must_use]
    pub fn find(&self, node_id: &NodeId) -> Option<&SemanticNode> {
        if self.id() == node_id {
            return Some(self);
        }
        if let Self::Group { children, .. } = self {
            for child in children {
                if let Some(found) = child.find(node_id) {
                    return Some(found);
                }
            }
        }
        None
    }

    /// Mutably looks up a descendant node (or self) by `node_id`.
    pub fn find_mut(&mut self, node_id: &NodeId) -> Option<&mut SemanticNode> {
        if self.id() == node_id {
            return Some(self);
        }
        if let Self::Group { children, .. } = self {
            for child in children {
                if let Some(found) = child.find_mut(node_id) {
                    return Some(found);
                }
            }
        }
        None
    }
}

/// Top-level semantic UI surface owned by the mainframe and mounted on one or more terminals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Surface {
    /// Unique surface identifier.
    pub id: SurfaceId,
    /// Human-readable surface title.
    pub title: String,
    /// Functional domain.
    pub domain: SurfaceDomain,
    /// Abstract layout hint.
    pub layout: LayoutHint,
    /// Monotonically increasing revision number.
    pub revision: u64,
    /// Root semantic node.
    pub root: SemanticNode,
}

impl Surface {
    /// Validates tree depth, total node count, unique `NodeId`s, and finite slider/sparkbar bounds.
    pub fn validate(&self) -> Result<(), TerminalError> {
        if self.id.as_str().is_empty() {
            return Err(TerminalError::InvalidSurface {
                reason: "surface id must not be empty".to_owned(),
            });
        }
        let mut seen = HashSet::new();
        let mut count = 0usize;
        validate_node(&self.root, 1, &mut count, &mut seen)
    }

    /// Finds a node inside this surface by [`NodeId`].
    #[must_use]
    pub fn find_node(&self, node_id: &NodeId) -> Option<&SemanticNode> {
        self.root.find(node_id)
    }
}

fn validate_node(
    node: &SemanticNode,
    depth: usize,
    count: &mut usize,
    seen: &mut HashSet<String>,
) -> Result<(), TerminalError> {
    if depth > MAX_TREE_DEPTH {
        return Err(TerminalError::InvalidSurface {
            reason: format!("tree depth exceeded {MAX_TREE_DEPTH}"),
        });
    }
    *count += 1;
    if *count > MAX_TREE_NODES {
        return Err(TerminalError::InvalidSurface {
            reason: format!("tree node count exceeded {MAX_TREE_NODES}"),
        });
    }
    let id = node.id().as_str();
    if id.is_empty() {
        return Err(TerminalError::InvalidSurface {
            reason: "node id must not be empty".to_owned(),
        });
    }
    if !seen.insert(id.to_owned()) {
        return Err(TerminalError::InvalidSurface {
            reason: format!("duplicate node id `{id}`"),
        });
    }
    match node {
        SemanticNode::Slider {
            min,
            max,
            step,
            value,
            ..
        } => {
            if !min.is_finite() || !max.is_finite() || !step.is_finite() || !value.is_finite() {
                return Err(TerminalError::InvalidSurface {
                    reason: format!("slider `{id}` has non-finite bounds or value"),
                });
            }
            if min > max || *step <= 0.0 {
                return Err(TerminalError::InvalidSurface {
                    reason: format!("slider `{id}` has invalid min/max/step"),
                });
            }
        }
        SemanticNode::SparkBar { samples, .. } => {
            if samples.len() > 64 {
                return Err(TerminalError::InvalidSurface {
                    reason: format!("spark_bar `{id}` exceeds 64 samples"),
                });
            }
            if samples.iter().any(|v| !v.is_finite()) {
                return Err(TerminalError::InvalidSurface {
                    reason: format!("spark_bar `{id}` contains non-finite sample"),
                });
            }
        }
        SemanticNode::Group { children, .. } => {
            for child in children {
                validate_node(child, depth + 1, count, seen)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Atomic patch operation updating a mounted [`Surface`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UiPatchOp {
    /// Update surface title / domain / layout metadata.
    UpdateMeta {
        /// Updated title.
        title: String,
        /// Updated domain.
        domain: SurfaceDomain,
        /// Updated layout hint.
        layout: LayoutHint,
    },
    /// Update a toggle node's checked state.
    UpdateToggle {
        /// Target node identifier.
        node_id: NodeId,
        /// New checked state.
        checked: bool,
    },
    /// Update a slider node's numeric value.
    UpdateSlider {
        /// Target node identifier.
        node_id: NodeId,
        /// New numeric value.
        value: f64,
    },
    /// Update a lock control's locked state.
    UpdateLock {
        /// Target node identifier.
        node_id: NodeId,
        /// New locked state.
        locked: bool,
    },
    /// Update a metric's displayed value and trend.
    UpdateMetric {
        /// Target node identifier.
        node_id: NodeId,
        /// New formatted value.
        value: String,
        /// New trend hint.
        trend: Option<Trend>,
    },
    /// Update a status badge's text and tone.
    UpdateBadge {
        /// Target node identifier.
        node_id: NodeId,
        /// New label.
        label: String,
        /// New tone.
        tone: SemanticTone,
    },
    /// Update active item on a `Nav` node.
    UpdateNavActive {
        /// Target node identifier.
        node_id: NodeId,
        /// Newly active item identifier.
        active_id: String,
    },
    /// Update sparkbar sample data.
    UpdateSparkBar {
        /// Target node identifier.
        node_id: NodeId,
        /// Replacement sample slice.
        samples: Vec<f32>,
    },
    /// Update transcript entries and assistant turn state.
    UpdateTranscript {
        /// Target node identifier.
        node_id: NodeId,
        /// Replacement transcript entries.
        entries: Vec<TranscriptEntry>,
        /// New assistant turn state.
        agent_state: AssistantState,
    },
    /// Replace a single node in place (when structural properties changed).
    ReplaceNode {
        /// Replacement node (matched by `node.id()`).
        node: SemanticNode,
    },
    /// Fallback full root replacement (when tree topology changed).
    ReplaceRoot {
        /// Replacement root node.
        root: SemanticNode,
    },
}

/// Ordered list of incremental operations advancing a [`Surface`] from `base_revision` to `revision`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiPatch {
    /// Target surface identifier.
    pub surface_id: SurfaceId,
    /// Revision the receiver must currently hold.
    pub base_revision: u64,
    /// Resulting revision after applying `ops`.
    pub revision: u64,
    /// Ordered patch operations.
    pub ops: Vec<UiPatchOp>,
}

/// Computes a minimal [`UiPatch`] transforming `old` into `new`.
#[must_use]
pub fn diff_surface(old: &Surface, new: &Surface) -> UiPatch {
    let mut ops = Vec::new();
    if old.title != new.title || old.domain != new.domain || old.layout != new.layout {
        ops.push(UiPatchOp::UpdateMeta {
            title: new.title.clone(),
            domain: new.domain,
            layout: new.layout,
        });
    }
    if old.root != new.root && !diff_nodes(&old.root, &new.root, &mut ops) {
        ops.push(UiPatchOp::ReplaceRoot {
            root: new.root.clone(),
        });
    }
    UiPatch {
        surface_id: new.id.clone(),
        base_revision: old.revision,
        revision: new.revision,
        ops,
    }
}

/// Returns `true` if `old` -> `new` was expressed via fine-grained ops; `false` if parent should replace.
fn diff_nodes(old: &SemanticNode, new: &SemanticNode, ops: &mut Vec<UiPatchOp>) -> bool {
    if old == new {
        return true;
    }
    if old.id() != new.id() {
        return false;
    }
    match (old, new) {
        (
            SemanticNode::Group {
                title: ot,
                direction: od,
                children: oc,
                ..
            },
            SemanticNode::Group {
                title: nt,
                direction: nd,
                children: nc,
                ..
            },
        ) if ot == nt && od == nd && oc.len() == nc.len() => {
            let start = ops.len();
            for (o_child, n_child) in oc.iter().zip(nc.iter()) {
                if !diff_nodes(o_child, n_child, ops) {
                    ops.truncate(start);
                    return false;
                }
            }
            true
        }
        (
            SemanticNode::Toggle {
                id,
                label: ol,
                checked: oc,
                min_trust: omt,
            },
            SemanticNode::Toggle {
                label: nl,
                checked: nc,
                min_trust: nmt,
                ..
            },
        ) if ol == nl && omt == nmt => {
            if oc != nc {
                ops.push(UiPatchOp::UpdateToggle {
                    node_id: id.clone(),
                    checked: *nc,
                });
            }
            true
        }
        (
            SemanticNode::Slider {
                id,
                label: ol,
                min: omin,
                max: omax,
                step: os,
                value: ov,
                unit: ou,
                min_trust: omt,
            },
            SemanticNode::Slider {
                label: nl,
                min: nmin,
                max: nmax,
                step: ns,
                value: nv,
                unit: nu,
                min_trust: nmt,
                ..
            },
        ) if ol == nl && omin == nmin && omax == nmax && os == ns && ou == nu && omt == nmt => {
            if ov != nv {
                ops.push(UiPatchOp::UpdateSlider {
                    node_id: id.clone(),
                    value: *nv,
                });
            }
            true
        }
        (
            SemanticNode::LockControl {
                id,
                label: ol,
                locked: olk,
                unlock_min_trust: omt,
            },
            SemanticNode::LockControl {
                label: nl,
                locked: nlk,
                unlock_min_trust: nmt,
                ..
            },
        ) if ol == nl && omt == nmt => {
            if olk != nlk {
                ops.push(UiPatchOp::UpdateLock {
                    node_id: id.clone(),
                    locked: *nlk,
                });
            }
            true
        }
        (
            SemanticNode::Metric {
                id,
                label: ol,
                value: ov,
                unit: ou,
                trend: ot,
            },
            SemanticNode::Metric {
                label: nl,
                value: nv,
                unit: nu,
                trend: nt,
                ..
            },
        ) if ol == nl && ou == nu => {
            if ov != nv || ot != nt {
                ops.push(UiPatchOp::UpdateMetric {
                    node_id: id.clone(),
                    value: nv.clone(),
                    trend: *nt,
                });
            }
            true
        }
        (SemanticNode::StatusBadge { id, .. }, SemanticNode::StatusBadge { label, tone, .. }) => {
            ops.push(UiPatchOp::UpdateBadge {
                node_id: id.clone(),
                label: label.clone(),
                tone: *tone,
            });
            true
        }
        (
            SemanticNode::Nav {
                id,
                items: oi,
                active_id: oa,
            },
            SemanticNode::Nav {
                items: ni,
                active_id: na,
                ..
            },
        ) if oi == ni => {
            if oa != na {
                ops.push(UiPatchOp::UpdateNavActive {
                    node_id: id.clone(),
                    active_id: na.clone(),
                });
            }
            true
        }
        (
            SemanticNode::SparkBar {
                id,
                label: ol,
                unit: ou,
                ..
            },
            SemanticNode::SparkBar {
                label: nl,
                samples,
                unit: nu,
                ..
            },
        ) if ol == nl && ou == nu => {
            ops.push(UiPatchOp::UpdateSparkBar {
                node_id: id.clone(),
                samples: samples.clone(),
            });
            true
        }
        (
            SemanticNode::Transcript { id, .. },
            SemanticNode::Transcript {
                entries,
                agent_state,
                ..
            },
        ) => {
            ops.push(UiPatchOp::UpdateTranscript {
                node_id: id.clone(),
                entries: entries.clone(),
                agent_state: *agent_state,
            });
            true
        }
        _ => {
            ops.push(UiPatchOp::ReplaceNode { node: new.clone() });
            true
        }
    }
}

/// Applies `patch` to `surface`, validating revision continuity and resulting tree invariants.
pub fn apply_patch(surface: &mut Surface, patch: &UiPatch) -> Result<(), TerminalError> {
    if surface.id != patch.surface_id {
        return Err(TerminalError::PatchMismatch {
            surface_id: patch.surface_id.clone(),
            reason: format!("surface id mismatch (have `{}`)", surface.id),
        });
    }
    if surface.revision != patch.base_revision {
        return Err(TerminalError::PatchMismatch {
            surface_id: patch.surface_id.clone(),
            reason: format!(
                "revision mismatch (have {}, patch expects {})",
                surface.revision, patch.base_revision
            ),
        });
    }
    let mut candidate = surface.clone();
    for op in &patch.ops {
        match op {
            UiPatchOp::UpdateMeta {
                title,
                domain,
                layout,
            } => {
                candidate.title = title.clone();
                candidate.domain = *domain;
                candidate.layout = *layout;
            }
            UiPatchOp::UpdateToggle { node_id, checked } => {
                match candidate.root.find_mut(node_id) {
                    Some(SemanticNode::Toggle { checked: c, .. }) => *c = *checked,
                    _ => {
                        return Err(TerminalError::PatchMismatch {
                            surface_id: patch.surface_id.clone(),
                            reason: format!("toggle `{node_id}` not found"),
                        });
                    }
                }
            }
            UiPatchOp::UpdateSlider { node_id, value } => match candidate.root.find_mut(node_id) {
                Some(SemanticNode::Slider { value: v, .. }) => *v = *value,
                _ => {
                    return Err(TerminalError::PatchMismatch {
                        surface_id: patch.surface_id.clone(),
                        reason: format!("slider `{node_id}` not found"),
                    });
                }
            },
            UiPatchOp::UpdateLock { node_id, locked } => match candidate.root.find_mut(node_id) {
                Some(SemanticNode::LockControl { locked: l, .. }) => *l = *locked,
                _ => {
                    return Err(TerminalError::PatchMismatch {
                        surface_id: patch.surface_id.clone(),
                        reason: format!("lock `{node_id}` not found"),
                    });
                }
            },
            UiPatchOp::UpdateMetric {
                node_id,
                value,
                trend,
            } => match candidate.root.find_mut(node_id) {
                Some(SemanticNode::Metric {
                    value: v, trend: t, ..
                }) => {
                    *v = value.clone();
                    *t = *trend;
                }
                _ => {
                    return Err(TerminalError::PatchMismatch {
                        surface_id: patch.surface_id.clone(),
                        reason: format!("metric `{node_id}` not found"),
                    });
                }
            },
            UiPatchOp::UpdateBadge {
                node_id,
                label,
                tone,
            } => match candidate.root.find_mut(node_id) {
                Some(SemanticNode::StatusBadge {
                    label: l, tone: t, ..
                }) => {
                    *l = label.clone();
                    *t = *tone;
                }
                _ => {
                    return Err(TerminalError::PatchMismatch {
                        surface_id: patch.surface_id.clone(),
                        reason: format!("badge `{node_id}` not found"),
                    });
                }
            },
            UiPatchOp::UpdateNavActive { node_id, active_id } => {
                match candidate.root.find_mut(node_id) {
                    Some(SemanticNode::Nav { active_id: a, .. }) => *a = active_id.clone(),
                    _ => {
                        return Err(TerminalError::PatchMismatch {
                            surface_id: patch.surface_id.clone(),
                            reason: format!("nav `{node_id}` not found"),
                        });
                    }
                }
            }
            UiPatchOp::UpdateSparkBar { node_id, samples } => {
                match candidate.root.find_mut(node_id) {
                    Some(SemanticNode::SparkBar { samples: s, .. }) => *s = samples.clone(),
                    _ => {
                        return Err(TerminalError::PatchMismatch {
                            surface_id: patch.surface_id.clone(),
                            reason: format!("spark_bar `{node_id}` not found"),
                        });
                    }
                }
            }
            UiPatchOp::UpdateTranscript {
                node_id,
                entries,
                agent_state,
            } => match candidate.root.find_mut(node_id) {
                Some(SemanticNode::Transcript {
                    entries: e,
                    agent_state: s,
                    ..
                }) => {
                    *e = entries.clone();
                    *s = *agent_state;
                }
                _ => {
                    return Err(TerminalError::PatchMismatch {
                        surface_id: patch.surface_id.clone(),
                        reason: format!("transcript `{node_id}` not found"),
                    });
                }
            },
            UiPatchOp::ReplaceNode { node } => match candidate.root.find_mut(node.id()) {
                Some(slot) => *slot = node.clone(),
                None => {
                    return Err(TerminalError::PatchMismatch {
                        surface_id: patch.surface_id.clone(),
                        reason: format!("node `{}` not found for replacement", node.id()),
                    });
                }
            },
            UiPatchOp::ReplaceRoot { root } => {
                candidate.root = root.clone();
            }
        }
    }
    candidate.revision = patch.revision;
    candidate.validate()?;
    *surface = candidate;
    Ok(())
}
