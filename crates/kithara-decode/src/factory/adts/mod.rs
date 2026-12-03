mod framing;
mod open;

pub(super) use framing::AdtsFraming;
#[cfg(any(apple_backend, feature = "symphonia"))]
pub(super) use open::track_with_profile;
pub(super) use open::{build_adts_decoder, source_start};
