use std::sync::Arc;
use std::sync::mpsc::Receiver;

use hebbian_contracts::{LoggedEvent, Sample};

use crate::arm_requests::{ArmInbox, arm_channel};
use crate::controller_bridge::LoopArm;

pub struct ControllerEndpoint {
    #[doc(hidden)]
    pub inbox: ArmInbox,
    pub(crate) samples: SampleRecycler,
    pub(crate) publish_sample: Box<dyn Fn(Sample) + Send>,
    pub(crate) publish_log: Arc<dyn Fn(LoggedEvent) + Send + Sync>,
}

impl ControllerEndpoint {
    pub fn channel(
        returned_samples: Receiver<Sample>,
        publish_sample: impl Fn(Sample) + Send + 'static,
        publish_log: impl Fn(LoggedEvent) + Send + Sync + 'static,
    ) -> (LoopArm, Self) {
        let (handle, inbox) = arm_channel();
        (
            LoopArm::new(handle),
            Self::new(inbox, returned_samples, publish_sample, publish_log),
        )
    }

    pub(crate) fn new(
        inbox: ArmInbox,
        returned_samples: Receiver<Sample>,
        publish_sample: impl Fn(Sample) + Send + 'static,
        publish_log: impl Fn(LoggedEvent) + Send + Sync + 'static,
    ) -> Self {
        Self {
            inbox,
            samples: SampleRecycler {
                returned: returned_samples,
            },
            publish_sample: Box::new(publish_sample),
            publish_log: Arc::new(publish_log),
        }
    }
}

// WHY: Recycle sample buffers after the writer sends them to avoid allocations in the control loop.
pub(crate) struct SampleRecycler {
    pub(crate) returned: Receiver<Sample>,
}

impl SampleRecycler {
    pub(crate) fn checkout(&self) -> Sample {
        self.returned.try_recv().unwrap_or_else(|_| Sample::blank())
    }
}
