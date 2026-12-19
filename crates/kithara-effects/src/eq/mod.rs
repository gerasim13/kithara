mod band;
mod config;
mod error;
mod graphic;
mod isolator;
mod stereo;

pub use band::{
    EqBandConfig, EqBandConfigChange, EqBandConfigControl, FilterKind, generate_log_spaced_bands,
};
pub use config::EqConfig;
pub use error::EqError;
pub use graphic::{GRAPHIC_EQ_CENTRES, GraphicEq, GraphicEqConfig, GraphicEqPreset};
pub use isolator::IsolatorEq;
pub use stereo::{EqLayout, GainShapeError, StereoEq};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod graphic_tests;
