use std::{fmt::Write as _, num::NonZeroU32};

use firewheel::{
    StreamInfo,
    channel_config::{ChannelConfig, ChannelCount},
    node::{
        AudioNode, AudioNodeInfo, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig,
        NodeError, ProcBuffers, ProcExtra, ProcInfo, ProcStreamCtx, ProcessStatus,
    },
};
use kithara_dsp::filter::FilterError;
use kithara_effects::eq::GraphicEq;
use kithara_test_utils::kithara;

use super::spans::applied_spans;
use crate::session::transport::report_graphic_eq;

pub(crate) struct GraphicEqNode;

impl AudioNode for GraphicEqNode {
    type Configuration = EmptyConfig;

    fn construct_processor(
        &self,
        _config: &EmptyConfig,
        cx: ConstructProcessorContext,
    ) -> Result<impl AudioNodeProcessor, NodeError> {
        GraphicEqProcessor::new(cx.stream_info.sample_rate)
            .map_err(|error| NodeError(Box::new(error)))
    }

    fn info(&self, _config: &EmptyConfig) -> Result<AudioNodeInfo, NodeError> {
        Ok(AudioNodeInfo::new()
            .debug_name("session_graphic_eq")
            .channel_config(ChannelConfig {
                num_inputs: ChannelCount::STEREO,
                num_outputs: ChannelCount::STEREO,
            }))
    }
}

struct GraphicEqProcessor {
    eq: GraphicEq,
    muted: bool,
}

impl GraphicEqProcessor {
    fn new(rate: NonZeroU32) -> Result<Self, FilterError> {
        Ok(Self {
            eq: GraphicEq::new(rate)?,
            muted: false,
        })
    }
}

impl AudioNodeProcessor for GraphicEqProcessor {
    fn new_stream(&mut self, stream_info: &StreamInfo, context: &mut ProcStreamCtx) {
        self.muted = self.eq.retune(stream_info.sample_rate).is_err();
        report_graphic_eq(context.store, None);
        if self.muted {
            let _ = context
                .logger
                .try_error("master graphic EQ cannot run at this stream rate");
        }
    }

    #[kithara::rtsan_forbid_blocking]
    fn process(
        &mut self,
        info: &ProcInfo,
        buffers: ProcBuffers,
        extra: &mut ProcExtra,
    ) -> ProcessStatus {
        let Some(spans) = applied_spans(&extra.store, info.frames) else {
            report_graphic_eq(&mut extra.store, None);
            return ProcessStatus::Bypass;
        };
        if spans
            .clone()
            .all(|(_, span)| !span.settings().master_eq().enabled())
        {
            if let Some((_, span)) = spans.last() {
                self.muted = self.eq.configure(span.settings().master_eq()).is_err();
            }
            report_graphic_eq(&mut extra.store, None);
            return ProcessStatus::Bypass;
        }
        let ([in_left, in_right, ..], [out_left, out_right, ..]) =
            (buffers.inputs, buffers.outputs)
        else {
            return ProcessStatus::Bypass;
        };
        let (Some(in_left), Some(in_right), Some(left), Some(right)) = (
            in_left.get(..info.frames),
            in_right.get(..info.frames),
            out_left.get_mut(..info.frames),
            out_right.get_mut(..info.frames),
        ) else {
            return ProcessStatus::Bypass;
        };
        left.copy_from_slice(in_left);
        right.copy_from_slice(in_right);
        let mut peaks = None;
        for (range, span) in spans {
            let config = span.settings().master_eq();
            match self.eq.configure(config) {
                Ok(()) => self.muted = false,
                Err(error) => {
                    let _ = extra.logger.try_error_with(|line| {
                        let _ = write!(line, "master graphic EQ configuration failed: {error}");
                    });
                    self.muted = true;
                }
            }
            if !config.enabled() {
                peaks = None;
                continue;
            }
            if self.muted {
                left[range.clone()].fill(0.0);
                right[range].fill(0.0);
                peaks = None;
                continue;
            }
            match self.eq.process(&mut left[range.clone()], &mut right[range]) {
                Ok(Some(current)) => {
                    let values = peaks.get_or_insert([0.0_f32; 10]);
                    for (peak, current) in values.iter_mut().zip(current) {
                        *peak = peak.max(current);
                    }
                }
                Ok(None) => peaks = None,
                Err(_) => {
                    report_graphic_eq(&mut extra.store, None);
                    return ProcessStatus::ClearAllOutputs;
                }
            }
        }
        report_graphic_eq(&mut extra.store, peaks);
        ProcessStatus::OutputsModified
    }
}

#[cfg(test)]
#[path = "graphic_eq_tests.rs"]
mod tests;
