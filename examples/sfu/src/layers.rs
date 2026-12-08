//! Which layer each subscriber gets.
//!
//! The publisher's layers are its simulcast streams (by RID; one stream without RID when it
//! does not simulcast), ordered by bitrate: the target the publisher announces in the video
//! layers allocation extension when it sends one, else what the SFU measured over the last
//! second. A layer that sent nothing in that second is gone (a publisher short of bandwidth
//! stops its top layers) and leaves the list.
//!
//! Each subscriber's **target** is the layer it is set to by hand (the knob), or the highest
//! layer whose bitrate fits its estimate with some headroom ([`choose`]), the estimate being the
//! congestion controller's target for its video sender (the engine's GCC on transport-wide
//! feedback or REMB). Going down is immediate; going up waits until the estimate has allowed it
//! for [`LayerPolicy::up_hold`], so that a passing peak does not cost a key frame each way.
//!
//! The **current** layer is the one being forwarded. It changes to the target only at the first
//! packet of a key frame of the target layer ([`SubscriberLayers::on_packet`]): the receiver
//! cannot decode the new layer from anything earlier. Until one comes the old layer goes on,
//! and the SFU asks the publisher for a key frame of the target layer (a PLI, at most one per
//! [`LayerPolicy::keyframe_interval`]).

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

/// The knobs of layer selection.
#[derive(Debug, Clone, Copy)]
pub struct LayerPolicy {
    /// The share of the estimate a layer may take (0.9: a layer is chosen when its bitrate is
    /// at most 90 % of the estimate).
    pub headroom: f64,
    /// How long the estimate must allow a higher layer before the target moves up.
    pub up_hold: Duration,
    /// The shortest time between two key frame requests for one layer.
    pub keyframe_interval: Duration,
    /// The window over which layer bitrates are measured; a layer silent for that long is gone.
    pub window: Duration,
}

impl Default for LayerPolicy {
    fn default() -> Self {
        Self {
            headroom: 0.9,
            up_hold: Duration::from_secs(2),
            keyframe_interval: Duration::from_millis(500),
            window: Duration::from_secs(1),
        }
    }
}

/// One layer of the publisher: its RID ("" without simulcast) and its bitrate in bit/s.
#[derive(Debug, Clone, PartialEq)]
pub struct Layer {
    /// The RID.
    pub rid: String,
    /// Bits per second.
    pub bitrate_bps: f64,
}

/// The highest of `layers` (ascending by bitrate) whose bitrate is at most `estimate_bps` times
/// `headroom`; the lowest when none fits; `None` without layers. Without an estimate, the
/// lowest: a subscriber starts low and climbs.
pub fn choose(layers: &[Layer], estimate_bps: Option<f64>, headroom: f64) -> Option<&str> {
    let lowest = layers.first()?;
    let Some(estimate) = estimate_bps else {
        return Some(&lowest.rid);
    };
    Some(
        &layers
            .iter()
            .rev()
            .find(|l| l.bitrate_bps <= estimate * headroom)
            .unwrap_or(lowest)
            .rid,
    )
}

/// Received bytes per layer over a sliding window.
#[derive(Debug, Clone, Default)]
pub struct LayerRates {
    samples: HashMap<String, VecDeque<(Instant, usize)>>,
}

impl LayerRates {
    /// `bytes` of layer `rid` arrived at `now`.
    pub fn record(&mut self, now: Instant, rid: &str, bytes: usize) {
        self.samples
            .entry(rid.to_owned())
            .or_default()
            .push_back((now, bytes));
    }

    /// Each layer that sent in the last `window`, with its bitrate over it.
    pub fn rates(&mut self, now: Instant, window: Duration) -> Vec<(String, f64)> {
        let since = now.checked_sub(window);
        let mut out = vec![];
        self.samples.retain(|rid, samples| {
            while samples
                .front()
                .is_some_and(|(at, _)| since.is_some_and(|s| *at < s))
            {
                samples.pop_front();
            }
            if samples.is_empty() {
                return false;
            }
            let bytes: usize = samples.iter().map(|(_, b)| b).sum();
            out.push((rid.clone(), bytes as f64 * 8.0 / window.as_secs_f64()));
            true
        });
        out
    }
}

/// What to do with a packet of the publisher's video for one subscriber.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Forward it (a packet of the current layer).
    Forward,
    /// Switch to its layer here (the first packet of a key frame of the target) and forward it.
    Switch,
    /// Not this subscriber's.
    Drop,
}

/// One subscriber's layer state (module documentation).
#[derive(Debug, Clone, Default)]
pub struct SubscriberLayers {
    manual: Option<String>,
    current: Option<String>,
    target: Option<String>,
    /// A higher layer the estimate allows, and since when.
    up_since: Option<(String, Instant)>,
    last_keyframe_request: Option<Instant>,
}

impl SubscriberLayers {
    /// The layer set by hand, `None` to follow the estimate.
    pub fn set_manual(&mut self, rid: Option<String>) {
        self.manual = rid;
    }

    /// The layer set by hand.
    pub fn manual(&self) -> Option<&str> {
        self.manual.as_deref()
    }

    /// The layer being forwarded.
    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }

    /// The layer wanted.
    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    /// Starts over: nothing forwarded (a new publisher). The target stays.
    pub fn reset(&mut self) {
        self.current = None;
        self.last_keyframe_request = None;
    }

    /// Decides the target again from `layers` (ascending) and the estimate. Returns whether it
    /// changed.
    pub fn update(
        &mut self,
        now: Instant,
        layers: &[Layer],
        estimate_bps: Option<f64>,
        policy: &LayerPolicy,
    ) -> bool {
        let position = |rid: &str| layers.iter().position(|l| l.rid == rid);
        let wanted = match self.manual.as_deref().filter(|m| position(m).is_some()) {
            Some(manual) => {
                self.up_since = None;
                Some(manual.to_owned())
            }
            None => {
                let chosen = choose(layers, estimate_bps, policy.headroom).map(str::to_owned);
                let target_at = self.target.as_deref().and_then(position);
                match (chosen, target_at) {
                    (Some(c), Some(t)) if position(&c).is_some_and(|p| p > t) => {
                        // Up: only once it has held for `up_hold`.
                        match &self.up_since {
                            Some((rid, since)) if *rid == c => {
                                if now.saturating_duration_since(*since) >= policy.up_hold {
                                    self.up_since = None;
                                    Some(c)
                                } else {
                                    self.target.clone()
                                }
                            }
                            _ => {
                                self.up_since = Some((c, now));
                                self.target.clone()
                            }
                        }
                    }
                    (chosen, _) => {
                        self.up_since = None;
                        chosen
                    }
                }
            }
        };
        let changed = wanted != self.target;
        self.target = wanted;
        changed
    }

    /// What to do with a packet of layer `rid`; `keyframe_start`: it is the first packet of a
    /// key frame.
    pub fn on_packet(&mut self, rid: &str, keyframe_start: bool) -> Decision {
        let is_target = self.target.as_deref() == Some(rid);
        if is_target && self.current != self.target && keyframe_start {
            self.current = self.target.clone();
            return Decision::Switch;
        }
        if self.current.as_deref() == Some(rid) {
            Decision::Forward
        } else {
            Decision::Drop
        }
    }

    /// The layer to ask a key frame of now, if any: the target, while it is not what is
    /// forwarded, at most once per `keyframe_interval`.
    pub fn keyframe_wanted(&mut self, now: Instant, policy: &LayerPolicy) -> Option<String> {
        let target = self.target.clone()?;
        if self.current.as_ref() == Some(&target) {
            return None;
        }
        if self
            .last_keyframe_request
            .is_some_and(|at| now.saturating_duration_since(at) < policy.keyframe_interval)
        {
            return None;
        }
        self.last_keyframe_request = Some(now);
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layers() -> Vec<Layer> {
        [("q", 150_000.0), ("h", 500_000.0), ("f", 1_500_000.0)]
            .into_iter()
            .map(|(rid, bitrate_bps)| Layer {
                rid: rid.to_owned(),
                bitrate_bps,
            })
            .collect()
    }

    #[test]
    fn the_highest_layer_that_fits_with_headroom() {
        let l = layers();
        assert_eq!(choose(&l, None, 0.9), Some("q"), "no estimate: start low");
        assert_eq!(
            choose(&l, Some(100_000.0), 0.9),
            Some("q"),
            "nothing fits: the lowest"
        );
        assert_eq!(choose(&l, Some(560_000.0), 0.9), Some("h"));
        assert_eq!(
            choose(&l, Some(550_000.0), 0.9),
            Some("q"),
            "500k > 0.9 x 550k"
        );
        assert_eq!(choose(&l, Some(5_000_000.0), 0.9), Some("f"));
        assert_eq!(choose(&[], Some(1.0), 0.9), None);
    }

    /// Down at once, up after `up_hold`; the manual layer wins while it exists.
    #[test]
    fn down_is_immediate_up_waits_and_manual_wins() {
        let t = Instant::now();
        let policy = LayerPolicy::default();
        let l = layers();
        let mut s = SubscriberLayers::default();
        assert!(s.update(t, &l, Some(5_000_000.0), &policy));
        assert_eq!(s.target(), Some("f"), "the first target is taken at once");
        assert!(s.update(t, &l, Some(600_000.0), &policy));
        assert_eq!(s.target(), Some("h"), "down at once");
        assert!(!s.update(t, &l, Some(5_000_000.0), &policy));
        assert!(!s.update(t + Duration::from_secs(1), &l, Some(5_000_000.0), &policy));
        assert_eq!(s.target(), Some("h"), "up waits");
        assert!(s.update(t + Duration::from_secs(2), &l, Some(5_000_000.0), &policy));
        assert_eq!(s.target(), Some("f"));
        s.set_manual(Some("q".to_owned()));
        assert!(s.update(t + Duration::from_secs(3), &l, Some(5_000_000.0), &policy));
        assert_eq!(s.target(), Some("q"));
        // A manual layer that is gone is not held to: the estimate decides.
        s.set_manual(Some("x".to_owned()));
        s.update(t + Duration::from_secs(4), &l, Some(100.0), &policy);
        assert_eq!(s.target(), Some("q"));
        assert_eq!(s.manual(), Some("x"));
    }

    /// The switch happens at a key frame of the target; until then the current layer goes on
    /// and key frames of the target are asked for, spaced by `keyframe_interval`.
    #[test]
    fn switching_waits_for_a_key_frame_of_the_target() {
        let t = Instant::now();
        let policy = LayerPolicy::default();
        let l = layers();
        let mut s = SubscriberLayers::default();
        s.set_manual(Some("h".to_owned()));
        s.update(t, &l, None, &policy);
        assert_eq!(
            s.on_packet("h", false),
            Decision::Drop,
            "nothing before a key frame"
        );
        assert_eq!(s.keyframe_wanted(t, &policy), Some("h".to_owned()));
        assert_eq!(
            s.keyframe_wanted(t + Duration::from_millis(100), &policy),
            None
        );
        assert_eq!(s.on_packet("h", true), Decision::Switch);
        assert_eq!(s.current(), Some("h"));
        assert_eq!(s.on_packet("h", false), Decision::Forward);
        assert_eq!(s.on_packet("q", true), Decision::Drop);
        assert_eq!(
            s.keyframe_wanted(t + Duration::from_secs(1), &policy),
            None,
            "on target"
        );
        s.set_manual(Some("q".to_owned()));
        s.update(t, &l, None, &policy);
        assert_eq!(
            s.on_packet("h", false),
            Decision::Forward,
            "the old layer goes on"
        );
        assert_eq!(s.on_packet("q", false), Decision::Drop);
        assert_eq!(
            s.keyframe_wanted(t + Duration::from_secs(1), &policy),
            Some("q".to_owned())
        );
        assert_eq!(s.on_packet("q", true), Decision::Switch);
        assert_eq!(s.on_packet("h", false), Decision::Drop);
        s.reset();
        assert_eq!(s.current(), None);
        assert_eq!(s.target(), Some("q"));
    }

    #[test]
    fn rates_over_the_window_and_silent_layers_leave() {
        let t = Instant::now() + Duration::from_secs(10);
        let mut r = LayerRates::default();
        for i in 0..10 {
            r.record(t + Duration::from_millis(100 * i), "h", 1000);
        }
        r.record(t, "q", 500);
        let mut rates = r.rates(t + Duration::from_millis(950), Duration::from_secs(1));
        rates.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            rates,
            vec![("h".to_owned(), 80_000.0), ("q".to_owned(), 4000.0)]
        );
        let rates = r.rates(t + Duration::from_millis(1500), Duration::from_secs(1));
        assert_eq!(
            rates,
            vec![("h".to_owned(), 40_000.0)],
            "q is gone, half of h left"
        );
    }
}
