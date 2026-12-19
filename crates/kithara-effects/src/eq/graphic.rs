use std::num::{NonZeroU32, NonZeroUsize};

use bon::bon;
use kithara_config::Config;
use kithara_dsp::{
    filter::{Biquad, Coefficients, FilterError, Hertz, Type},
    scale_in_place,
};

use crate::GainDb;

/// Fixed master graphic EQ centres in Hz.
pub const GRAPHIC_EQ_CENTRES: [f32; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

const CHUNK: usize = 256;
const BAND_Q: f64 = std::f64::consts::SQRT_2;

/// One complete master EQ setting. Default is flat and bypassed.
/// Preamp and band gains use finite dB, including the minimum value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Config)]
#[config(builder(existing), fields(value, get(copy)))]
#[non_exhaustive]
pub struct GraphicEqConfig {
    enabled: bool,
    preamp: GainDb,
    gains: [GainDb; 10],
}

#[bon]
impl GraphicEqConfig {
    #[builder(builder_type(vis = "pub"), start_fn(name = builder, vis = "pub"), finish_fn(vis = "pub"))]
    const fn new(
        #[builder(default)] enabled: bool,
        #[builder(default)] preamp: GainDb,
        #[builder(default)] gains: [GainDb; 10],
    ) -> Self {
        Self {
            enabled,
            preamp,
            gains,
        }
    }
}

/// Complete named settings. Recall enables the EQ, including Flat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicEqPreset {
    Flat,
    Rock,
    Speech,
}

impl GraphicEqPreset {
    /// Recalls preamp and every band gain together.
    #[must_use]
    pub fn config(self) -> GraphicEqConfig {
        let (preamp, gains) = match self {
            Self::Flat => (0.0, [0.0; 10]),
            Self::Rock => (-3.0, [4.0, 3.0, 2.0, 0.0, -2.0, -2.0, 0.0, 2.0, 3.0, 4.0]),
            Self::Speech => (
                -2.0,
                [-6.0, -4.0, -2.0, 0.0, 2.0, 3.0, 3.0, 1.0, -2.0, -4.0],
            ),
        };
        GraphicEqConfig::builder()
            .enabled(true)
            .preamp(GainDb::from(preamp))
            .gains(gains.map(GainDb::from))
            .build()
    }
}

/// Prepared stereo graphic EQ with ten parallel post-gain meters.
/// Audio uses a low shelf, eight peaking sections and a high shelf, Q sqrt(2).
/// Preamp feeds both banks. Meters use Butterworth low/high-pass end bands
/// and constant-peak band-pass interior bands, Q sqrt(2), then band gain.
/// Each peak measures that band's gained input, including flat. Centres
/// at or above Nyquist are inactive and report zero. Construction reserves
/// all state; processing and retuning neither allocate nor free. Bypass
/// skips both banks and leaves samples unchanged.
pub struct GraphicEq {
    rate: NonZeroU32,
    config: GraphicEqConfig,
    valid: bool,
    response: Biquad,
    analysis: Vec<Biquad>,
    active: [bool; 10],
    preamp: f32,
    gains: [f32; 10],
}

impl GraphicEq {
    /// Reserves both banks off the audio thread.
    /// # Errors
    /// Returns a filter setup or design error.
    pub fn new(rate: NonZeroU32) -> Result<Self, FilterError> {
        let stereo = NonZeroUsize::new(2).expect("stereo is nonzero");
        let sections = NonZeroUsize::new(10).expect("ten bands are nonzero");
        let mut eq = Self {
            rate,
            config: GraphicEqConfig::default(),
            valid: false,
            response: Biquad::new(stereo, sections)?,
            analysis: (0..10)
                .map(|_| Biquad::new(stereo, NonZeroUsize::MIN))
                .collect::<Result<_, _>>()?,
            active: [false; 10],
            preamp: 1.0,
            gains: [1.0; 10],
        };
        eq.retune(rate)?;
        Ok(eq)
    }

    /// Applies a complete setting in the reserved filter storage.
    /// # Errors
    /// Returns an invalid or unrepresentable filter design.
    pub fn configure(&mut self, config: GraphicEqConfig) -> Result<(), FilterError> {
        if self.valid && self.config == config {
            return Ok(());
        }
        let reset = !self.valid || self.config.enabled() != config.enabled();
        if !self.valid {
            self.design_analysis()?;
        }
        if !self.valid || self.config.gains() != config.gains() {
            self.valid = false;
            self.design_response(config.gains())?;
        }
        self.preamp = amplitude(config.preamp());
        self.gains = config.gains().map(amplitude);
        if reset {
            self.reset();
        }
        self.config = config;
        self.valid = true;
        Ok(())
    }

    fn design_response(&mut self, gains: [GainDb; 10]) -> Result<(), FilterError> {
        let rate =
            Hertz::from_hz(f64::from(self.rate.get())).map_err(|_| FilterError::Parameters)?;
        for (index, frequency) in GRAPHIC_EQ_CENTRES.into_iter().enumerate() {
            let coefficients = if self.active[index] {
                let kind = match index {
                    0 => Type::LowShelf(f64::from(f32::from(gains[index]))),
                    9 => Type::HighShelf(f64::from(f32::from(gains[index]))),
                    _ => Type::PeakingEQ(f64::from(f32::from(gains[index]))),
                };
                design(kind, rate, frequency, BAND_Q)?
            } else {
                identity()
            };
            self.response.retune(index, coefficients)?;
        }
        Ok(())
    }

    fn design_analysis(&mut self) -> Result<(), FilterError> {
        let rate =
            Hertz::from_hz(f64::from(self.rate.get())).map_err(|_| FilterError::Parameters)?;
        for (index, frequency) in GRAPHIC_EQ_CENTRES.into_iter().enumerate() {
            self.active[index] = f64::from(frequency) < f64::from(self.rate.get()) * 0.5;
            if !self.active[index] {
                continue;
            }
            let (kind, q) = match index {
                0 => (Type::LowPass, std::f64::consts::FRAC_1_SQRT_2),
                9 => (Type::HighPass, std::f64::consts::FRAC_1_SQRT_2),
                _ => (Type::BandPass, BAND_Q),
            };
            let mut coefficients = design(kind, rate, frequency, q)?;
            if matches!(kind, Type::BandPass) {
                coefficients.b0 /= q;
                coefficients.b1 /= q;
                coefficients.b2 /= q;
            }
            self.analysis[index].retune(0, coefficients)?;
        }
        Ok(())
    }

    /// Clears audio and meter history without changing settings.
    pub fn reset(&mut self) {
        self.response.reset();
        for filter in &mut self.analysis {
            filter.reset();
        }
    }

    /// Retunes the reserved banks for a new stream and clears history.
    /// # Errors
    /// Returns an invalid or unrepresentable filter design.
    pub fn retune(&mut self, rate: NonZeroU32) -> Result<(), FilterError> {
        self.valid = false;
        self.rate = rate;
        self.configure(self.config)
    }

    /// Processes equal stereo planes and returns their ten post-gain peaks.
    /// Returns no peaks during bypass. Empty active calls return ten zeros.
    /// # Errors
    /// Returns a shape or filter error. Invalid banks leave samples unchanged.
    pub fn process(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
    ) -> Result<Option<[f32; 10]>, FilterError> {
        if left.len() != right.len() {
            return Err(FilterError::Shape);
        }
        if !self.config.enabled() {
            return Ok(None);
        }
        if !self.valid {
            return Err(FilterError::Parameters);
        }
        let mut peaks = [0.0_f32; 10];
        for (left, right) in left.chunks_mut(CHUNK).zip(right.chunks_mut(CHUNK)) {
            scale_in_place(left, self.preamp);
            scale_in_place(right, self.preamp);
            let frames = left.len();
            for (index, filter) in self.analysis.iter_mut().enumerate() {
                if !self.active[index] {
                    continue;
                }
                let (mut band_left, mut band_right) = ([0.0; CHUNK], [0.0; CHUNK]);
                band_left[..frames].copy_from_slice(left);
                band_right[..frames].copy_from_slice(right);
                filter.process(
                    &mut [&mut band_left[..frames], &mut band_right[..frames]],
                    0..frames,
                )?;
                let peak = band_left[..frames]
                    .iter()
                    .chain(&band_right[..frames])
                    .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
                peaks[index] = peaks[index].max(peak * self.gains[index]);
            }
            self.response
                .process(&mut [&mut *left, &mut *right], 0..frames)?;
        }
        Ok(Some(peaks))
    }
}

fn amplitude(gain: GainDb) -> f32 {
    10.0_f32.powf(f32::from(gain) / 20.0)
}

fn design(
    kind: Type<f64>,
    rate: Hertz<f64>,
    frequency: f32,
    q: f64,
) -> Result<Coefficients<f64>, FilterError> {
    let frequency = Hertz::from_hz(f64::from(frequency)).map_err(|_| FilterError::Parameters)?;
    Coefficients::from_params(kind, rate, frequency, q).map_err(|_| FilterError::Parameters)
}

fn identity() -> Coefficients<f64> {
    Coefficients {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    }
}
