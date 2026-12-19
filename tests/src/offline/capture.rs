use std::num::NonZeroU32;

use kithara::{
    effects::{DeckEffect, FxParamChange, FxParamDescriptor},
    platform::sync::Arc,
    play::MixTapWriter,
};

use crate::{
    bufpool_ext::TestPools,
    offline::host::{FxSlot, TapProbe},
};

struct CapturedEffect {
    inner: Box<dyn DeckEffect>,
    input: MixTapWriter,
}

impl DeckEffect for CapturedEffect {
    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        self.input.write_stereo(input[0].len(), input[0], input[1]);
        self.inner.process(input, wet);
    }

    delegate::delegate! {
        to self.inner {
            fn parameters(&self) -> &[FxParamDescriptor];
            fn set(&mut self, change: FxParamChange);
            fn tail_exhausted(&self) -> bool;
            fn update_sample_rate(&mut self, sample_rate: NonZeroU32);
        }
    }
}

struct CaptureSlot {
    slot: FxSlot,
    capacity: usize,
    sender: kithara::platform::sync::mpsc::Sender<TapProbe>,
}

impl kithara::effects::FxSlot<TestPools> for CaptureSlot {
    fn parameters(&self) -> Vec<kithara::effects::FxSlotParam> {
        self.slot.parameters()
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &kithara::bufpool::PoolRegion<TestPools>,
    ) -> Result<Box<dyn DeckEffect>, kithara::effects::FxPrepareError> {
        let (effect, probe) =
            capture_effect(self.slot.prepare(rate, max_rate, pools)?, self.capacity);
        self.sender.send(probe).expect("capture receiver is live");
        Ok(effect)
    }
}

pub fn capture_slot(
    slot: FxSlot,
    capacity: usize,
    sender: kithara::platform::sync::mpsc::Sender<TapProbe>,
) -> FxSlot {
    Arc::new(CaptureSlot {
        slot,
        capacity,
        sender,
    })
}

/// Capture the actual pre-effect stereo input in bounded diagnostic storage.
pub fn capture_effect(
    inner: Box<dyn DeckEffect>,
    capacity_samples: usize,
) -> (Box<dyn DeckEffect>, TapProbe) {
    let (input, probe) = TapProbe::channel(capacity_samples);
    (Box::new(CapturedEffect { inner, input }), probe)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use ::kithara::effects::delay::{
        DelayTime, Feedback, FeedbackDelay, FeedbackDelayConfig, FeedbackHighPass,
    };
    use kithara_test_utils::{bufpool::pools, kithara};

    use super::*;

    fn delay() -> FeedbackDelay {
        FeedbackDelay::new(
            NonZeroU32::new(48_000).expect("test rate"),
            FeedbackDelayConfig::builder()
                .capacity(NonZeroUsize::new(8).expect("prepared delay history"))
                .time(DelayTime::checked(1.0).expect("one-frame delay"))
                .feedback(Feedback::MIN)
                .high_pass(FeedbackHighPass::MIN)
                .build()
                .expect("initial delay fits its capacity"),
            &pools(),
        )
        .expect("actual delay owner")
    }

    #[kithara::test]
    fn diagnostic_input_capture_preserves_the_actual_effect_output() {
        let mut reference = delay();
        let (mut captured, mut probe) = capture_effect(Box::new(delay()), 8);
        let input = [[0.25, -0.5, 0.75, -0.25], [-0.75, 0.5, -0.25, 0.125]];
        let mut expected = [[0.0; 4]; 2];
        let mut actual = [[0.0; 4]; 2];
        let [left, right] = &mut expected;
        reference.process([&input[0], &input[1]], [left, right]);
        let [left, right] = &mut actual;
        captured.process([&input[0], &input[1]], [left, right]);
        assert_eq!(actual, expected);
        assert_eq!(
            probe.drain(),
            input[0]
                .into_iter()
                .zip(input[1])
                .flat_map(|(left, right)| [left, right])
                .collect::<Vec<_>>()
        );
        assert_eq!(probe.drops(), 0);
    }

    #[kithara::test]
    fn diagnostic_input_loss_is_explicit_without_changing_the_effect() {
        let (mut captured, probe) = capture_effect(Box::new(delay()), 1);
        let mut actual = [[0.0; 4]; 2];
        let [left, right] = &mut actual;
        captured.process([&[0.25; 4], &[0.5; 4]], [left, right]);
        let mut expected = [[0.0; 4]; 2];
        let [left, right] = &mut expected;
        delay().process([&[0.25; 4], &[0.5; 4]], [left, right]);
        assert!(probe.drops() > 0);
        assert_eq!(actual, expected);
    }
}
