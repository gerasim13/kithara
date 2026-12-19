use rustfft::{FftPlanner, num_complex::Complex};

/// One output frame is the shared limit for every codec and event window.
pub(super) const ALIGNMENT_FRAMES: usize = 1;
const SEARCH_FRAMES: usize = 8_192;

#[derive(Debug)]
pub(super) struct Offset {
    /// Positive means the second deck is late.
    pub(super) frames: isize,
    pub(super) correlation: f64,
}

/// Linear, energy-normalised cross-correlation on the complete stereo window.
pub(super) fn offset(left: &[f32], right: &[f32]) -> Result<Offset, String> {
    if left.len() != right.len() || !left.len().is_multiple_of(2) {
        return Err("captures must contain the same number of stereo frames".to_owned());
    }
    if left.iter().chain(right).any(|sample| !sample.is_finite()) {
        return Err("captures contain non-finite samples".to_owned());
    }
    let frames = left.len() / 2;
    if frames < 4 {
        return Err("capture has no measurable window".to_owned());
    }
    let size = (frames * 2).next_power_of_two();
    let prepare = |pcm: &[f32]| {
        let mut spectrum = vec![Complex::new(0.0, 0.0); size];
        let mut energy = Vec::with_capacity(frames + 1);
        energy.push(0.0);
        let mut total_energy = 0.0;
        for (frame, sample) in pcm.chunks_exact(2).zip(&mut spectrum) {
            sample.re = (f64::from(frame[0]) + f64::from(frame[1])) * 0.5;
            total_energy += sample.re * sample.re;
            energy.push(total_energy);
        }
        (spectrum, energy)
    };
    let (mut a, energy_a) = prepare(left);
    let (mut b, energy_b) = prepare(right);
    if energy_a[frames] <= f64::EPSILON || energy_b[frames] <= f64::EPSILON {
        return Err("silent capture cannot prove alignment".to_owned());
    }
    let mut planner = FftPlanner::<f64>::new();
    let forward = planner.plan_fft_forward(size);
    forward.process(&mut a);
    forward.process(&mut b);
    for (a, b) in a.iter_mut().zip(b) {
        *a = a.conj() * b;
    }
    planner.plan_fft_inverse(size).process(&mut a);
    let bound = SEARCH_FRAMES.min(frames / 4);
    let bound = isize::try_from(bound).map_err(|error| error.to_string())?;
    let scale = num_traits::cast::<usize, f64>(size).ok_or("FFT size exceeds f64")?;
    let mut best = Offset {
        frames: 0,
        correlation: f64::NEG_INFINITY,
    };
    for lag in -bound..=bound {
        let shift = lag.unsigned_abs();
        let (start_a, start_b) = if lag < 0 { (shift, 0) } else { (0, shift) };
        let count = frames - shift;
        let power_a = energy_a[start_a + count] - energy_a[start_a];
        let power_b = energy_b[start_b + count] - energy_b[start_b];
        let power = (power_a * power_b).sqrt();
        if power <= f64::EPSILON {
            continue;
        }
        let index = if lag < 0 { size - shift } else { shift };
        let correlation = a[index].re / (scale * power);
        if correlation > best.correlation
            || (correlation == best.correlation && shift < best.frames.unsigned_abs())
        {
            best = Offset {
                frames: lag,
                correlation,
            };
        }
    }
    if best.correlation < 0.5 || best.frames.unsigned_abs() == bound.unsigned_abs() {
        return Err(format!(
            "no unambiguous correlation peak inside +/-{bound} frames: {best:?}"
        ));
    }
    Ok(best)
}

#[kithara_integration_tests::kithara::test(native)]
fn correlation_finds_signed_frame_offsets_and_lossy_gain() {
    let mut truth = vec![0.0; 8_192];
    for (index, level) in [(417, 0.9), (983, -0.5), (1_797, 0.7), (3_003, 0.4)] {
        truth[index * 2] = level;
        truth[index * 2 + 1] = level;
    }
    for delay in [0, 1, 2, 127] {
        let mut late = vec![0.0; truth.len()];
        for (source, target) in truth.iter().zip(&mut late[delay * 2..]) {
            *target = source * 0.7;
        }
        let expected = isize::try_from(delay).expect("bounded test offset");
        let measured = offset(&truth, &late).expect("delayed signal");
        assert_eq!(measured.frames, expected);
        assert_eq!(
            measured.frames.unsigned_abs() <= ALIGNMENT_FRAMES,
            delay <= 1
        );
        assert_eq!(
            offset(&late, &truth).expect("advanced signal").frames,
            -expected
        );
    }
}

#[kithara_integration_tests::kithara::test(native)]
fn correlation_rejects_missing_or_invalid_evidence() {
    assert!(offset(&[], &[]).is_err());
    assert!(offset(&[0.0; 128], &[0.0; 128]).is_err());
    assert!(offset(&[1.0; 128], &[1.0; 126]).is_err());
    assert!(offset(&[f32::NAN; 128], &[1.0; 128]).is_err());
}
