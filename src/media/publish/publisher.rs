//! Video publishing backend abstraction decoupling peer tracks from the
//! in-process [`super::encode_group::Registry`].
//!
//! Default implementation (`InProcessPublisher`) delegates directly to the
//! process-local `encode_group::REGISTRY` with zero behavioral change.
//! Phase 3 installs an IPC-backed publisher in Session 0 `host-core`.

use super::encode_group::{self, End, Joining, Key, Membership, Output, Registry, Vote};
use super::recovery;
use crate::platform::source::Snapshot;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Active stream subscription owned by one video track loop; leaving happens on drop.
pub(crate) trait VideoSubscription: Send {
    fn wanted(&self) -> &Key;
    fn group_key(&self) -> Key;
    fn retune(&mut self, key: &Key) -> bool;
    fn set_forwarded(&self, forwarded: Option<(u64, usize)>) -> bool;
    fn ended(&self) -> Option<End>;
    fn vote(&self, vote: Option<Vote>);
    fn request_keyframe(&self);
    fn report(
        &self,
        held: Option<recovery::Held>,
        request: Option<recovery::Request>,
        rtt: Option<Duration>,
    );
    fn aggregate(&self) -> Option<Vote>;
    fn has_others(&self) -> bool;
    fn last_frame(&self) -> Option<Instant>;
    fn delivered_rate(&mut self) -> Option<u64>;
    fn output_changed(&mut self) -> Option<Output>;
    fn cursor(&self) -> Option<Snapshot>;
}

/// Factory for opening or joining shared encoded video pipelines.
pub(crate) trait VideoPublisher: Send + Sync {
    fn join(
        &self,
        key: Key,
        size: (u32, u32),
        limit: usize,
        joining: Joining,
    ) -> Box<dyn VideoSubscription>;

    fn join_forwarded(
        &self,
        key: Key,
        size: (u32, u32),
        joining: Joining,
    ) -> Box<dyn VideoSubscription>;

    /// Whether the underlying capture/encode backend is mid-session-transition
    /// (e.g., Session 0 `host-core` hot-swapping `session-agent`), during which
    /// peer tracks should freeze GoogCC (`transport.pause()`) while keeping
    /// their stream subscriptions alive for instant IDR recovery.
    fn is_transitioning(&self) -> bool {
        false
    }
}

/// Default process-local video publisher backed by an [`encode_group::Registry`].
pub(crate) struct InProcessPublisher {
    registry: Arc<Registry>,
}

impl InProcessPublisher {
    pub(crate) fn new(registry: Arc<Registry>) -> Self {
        Self { registry }
    }
}

struct InProcessSubscription {
    registry: Arc<Registry>,
    membership: Membership,
}

impl VideoSubscription for InProcessSubscription {
    fn wanted(&self) -> &Key {
        &self.membership.wanted
    }
    fn group_key(&self) -> Key {
        self.membership.group_key()
    }
    fn retune(&mut self, key: &Key) -> bool {
        self.registry.retune(&mut self.membership, key)
    }
    fn set_forwarded(&self, forwarded: Option<(u64, usize)>) -> bool {
        self.membership.set_forwarded(forwarded)
    }
    fn ended(&self) -> Option<End> {
        self.membership.ended()
    }
    fn vote(&self, vote: Option<Vote>) {
        self.membership.vote(vote)
    }
    fn request_keyframe(&self) {
        self.membership.request_keyframe()
    }
    fn report(
        &self,
        held: Option<recovery::Held>,
        request: Option<recovery::Request>,
        rtt: Option<Duration>,
    ) {
        self.membership.report(held, request, rtt)
    }
    fn aggregate(&self) -> Option<Vote> {
        self.membership.aggregate()
    }
    fn has_others(&self) -> bool {
        self.membership.has_others()
    }
    fn last_frame(&self) -> Option<Instant> {
        self.membership.last_frame()
    }
    fn delivered_rate(&mut self) -> Option<u64> {
        self.membership.delivered_rate()
    }
    fn output_changed(&mut self) -> Option<Output> {
        self.membership.output_changed()
    }
    fn cursor(&self) -> Option<Snapshot> {
        self.membership.cursor()
    }
}

impl VideoPublisher for InProcessPublisher {
    fn join(
        &self,
        key: Key,
        size: (u32, u32),
        limit: usize,
        joining: Joining,
    ) -> Box<dyn VideoSubscription> {
        let membership = self.registry.join(key, size, limit, joining);
        Box::new(InProcessSubscription {
            registry: self.registry.clone(),
            membership,
        })
    }

    fn join_forwarded(
        &self,
        key: Key,
        size: (u32, u32),
        joining: Joining,
    ) -> Box<dyn VideoSubscription> {
        let membership = self.registry.join_forwarded(key, size, joining);
        Box::new(InProcessSubscription {
            registry: self.registry.clone(),
            membership,
        })
    }
}

static ACTIVE_PUBLISHER: OnceLock<Arc<dyn VideoPublisher>> = OnceLock::new();

/// Install a custom process-wide video publisher (e.g., Session 0 IPC publisher)
/// before any peer tracks start. Returns `Err` if a publisher was already set.
#[allow(dead_code)]
pub(crate) fn install_active(
    publisher: Arc<dyn VideoPublisher>,
) -> Result<(), Arc<dyn VideoPublisher>> {
    ACTIVE_PUBLISHER.set(publisher)
}

/// The active process-wide video publisher (defaults to in-process `encode_group::REGISTRY`).
pub(crate) fn active() -> &'static Arc<dyn VideoPublisher> {
    ACTIVE_PUBLISHER.get_or_init(|| Arc::new(InProcessPublisher::new(encode_group::REGISTRY.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoding::{Backend, Format};
    use crate::media::geometry::Tier;
    use crate::media::publish::parameters::Target;
    use crate::media::publish::pipeline;
    use crate::platform::capture::{Screen, Source};
    use tokio::sync::mpsc;

    fn test_source() -> Source {
        Source::Screen(Screen {
            id: 0,
            device_name: r"\\.\DISPLAY1".into(),
            display_name: "Test".into(),
            width: 1920,
            height: 1080,
            left: 0,
            top: 0,
            primary: true,
            fps: 60,
            dpi_scale: Some(100),
            hdr: false,
            adapter: 1,
            render_adapter: Some(1),
            identity: None,
        })
    }

    fn test_key(fps: u32) -> Key {
        Key {
            source: r"\\.\DISPLAY1".into(),
            adapter: 1,
            backend: Backend::Nvidia,
            format: Format::AVC,
            hdr: false,
            maximum: (1920, 1080),
            fps,
            cursor: true,
            cinema: false,
            target: Target::Tier(Tier::P1080),
            isolated: 0,
            low: false,
        }
    }

    #[test]
    fn in_process_publisher_join_retune_vote_and_leave() {
        let registry = Arc::new(Registry::default());
        let publisher: Arc<dyn VideoPublisher> = Arc::new(InProcessPublisher::new(registry));
        let (tx, _rx) = mpsc::channel(4);
        let joining = Joining {
            frames: tx,
            clock: Instant::now(),
            av1_visible_size: true,
            start: pipeline::Start {
                source: test_source(),
                gpu_compatibility: false,
            },
        };
        let mut sub = publisher.join(test_key(60), (1920, 1080), encode_group::MAX_ENCODERS, joining);
        assert_eq!(sub.group_key().fps, 60);
        assert!(!sub.has_others());
        assert!(sub.ended().is_none());

        // Single member retunes in place.
        assert!(sub.retune(&test_key(30)));
        assert_eq!(sub.wanted().fps, 30);
        assert_eq!(sub.group_key().fps, 30);

        sub.vote(Some(Vote {
            peak: 6_000_000,
            ratio: 0.0,
            fps: 30,
        }));
        assert_eq!(sub.aggregate().unwrap().peak, 6_000_000);
        sub.request_keyframe();
        drop(sub);
    }
}
