use firewheel::node::NodeID;
use kithara_effects::{
    GainDb, LimiterConfig,
    eq::{GraphicEqConfig, GraphicEqPreset},
};

use super::*;
use crate::rt::{SessionOutput, production_master_fx};

fn production() -> TestState {
    let mut state = test_state(start_route_loss_stream);
    state.output = SessionOutput::new(
        LimiterConfig::default(),
        Vec::new(),
        production_master_fx(),
        crate::DEFAULT_MAX_SAMPLE_RATE,
        state.settings.config().sample_rate(),
        pools(),
    )
    .expect("production master output");
    insert(&mut state);
    state
}

fn node(state: &TestState, name: &str) -> NodeID {
    state
        .ctx
        .as_ref()
        .expect("context")
        .nodes()
        .find(|node| node.info.debug_name == name)
        .expect("named node")
        .id
}

fn feed(state: &mut TestState) {
    let head = state.session_output_node_id.expect("mix head");
    let ctx = state.ctx.as_mut().expect("context");
    let source = add_graph_node(ctx, DcNode(0.25)).expect("DC source");
    ctx.connect(source, head, &[(0, 0), (1, 1)], false)
        .expect("feed complete chain");
    ctx.update().expect("compile source");
}

fn observed(state: &mut TestState, clock: &mut u64, blocks: usize) -> Vec<f32> {
    let output = render_left(state, clock, blocks);
    state.owner.begin_pass();
    state.owner.pass();
    output
}

#[kithara::test]
fn production_graph_keeps_three_processors_then_graphic_eq_then_ducking() {
    let state = production();
    assert!(!state.settings.config().master_eq().enabled());
    let eq = node(&state, "session_graphic_eq");
    let ducking = node(&state, "session_master");
    let ctx = state.ctx.as_ref().expect("context");
    let mut current = state.session_output_node_id.expect("head");
    for _ in 0..3 {
        let entry = ctx
            .nodes()
            .find(|node| node.id == current)
            .expect("fixed processor");
        assert_eq!(entry.info.debug_name, "FxSend");
        current = ctx
            .edges()
            .find(|edge| edge.src_node == current && edge.src_port == 0)
            .expect("next fixed processor")
            .dst_node;
    }
    assert_eq!(current, eq);
    let next: Vec<_> = ctx.edges().filter(|edge| edge.src_node == eq).collect();
    assert_eq!(next.len(), 2);
    assert!(next.iter().all(|edge| edge.dst_node == ducking));
}

#[kithara::test]
fn default_bypass_matches_a_graph_without_the_eq_sample_for_sample() {
    let render = |without_eq| {
        let mut state = production();
        if without_eq {
            let eq = node(&state, "session_graphic_eq");
            let ctx = state.ctx.as_mut().expect("context");
            let removed = ctx.remove_node(eq).expect("remove EQ from reference graph");
            let predecessor = removed
                .iter()
                .find(|edge| edge.dst_node == eq)
                .expect("Drive")
                .src_node;
            let successor = removed
                .iter()
                .find(|edge| edge.src_node == eq)
                .expect("ducking")
                .dst_node;
            ctx.connect(predecessor, successor, &[(0, 0), (1, 1)], false)
                .expect("reference route");
            ctx.update().expect("compile reference graph");
        }
        feed(&mut state);
        let output = observed(&mut state, &mut 0, 8);
        assert_eq!(state.root_view.master_eq_peaks(), None);
        output.into_iter().map(f32::to_bits).collect::<Vec<_>>()
    };
    assert_eq!(render(false), render(true));
}

#[kithara::test]
fn active_flat_and_boost_publish_post_gain_peaks_before_ducking_and_off_clears_them() {
    let mut state = production();
    feed(&mut state);
    let mut clock = 0;
    observed(&mut state, &mut clock, 4);
    assert_eq!(state.root_view.master_eq_peaks(), None);
    let flat = GraphicEqConfig::builder()
        .enabled(true)
        .preamp(GainDb::from(-6.0))
        .build();
    configure_next(&mut state, HostSettingsChange::MasterEq(flat)).expect("flat enable");
    configure_next(
        &mut state,
        HostSettingsChange::Ducking(SessionDuckingMode::Hard),
    )
    .expect("duck");
    let output = observed(&mut state, &mut clock, 40);
    let flat_peaks = state.root_view.master_eq_peaks().expect("ten flat peaks");
    assert!(
        flat_peaks
            .iter()
            .all(|peak| peak.is_finite() && *peak >= 0.0)
    );
    let expected = 0.25 * 10.0_f32.powf(-6.0 / 20.0);
    assert!((flat_peaks[0] - expected).abs() < 0.001);
    assert!(output.last().expect("ducked output").abs() < expected * 0.1);
    let mut gains = [GainDb::DEFAULT; 10];
    gains[0] = GainDb::from(6.0);
    let boost = GraphicEqConfig::builder()
        .enabled(true)
        .preamp(flat.preamp())
        .gains(gains)
        .build();
    configure_next(&mut state, HostSettingsChange::MasterEq(boost)).expect("boost");
    observed(&mut state, &mut clock, 20);
    let boosted = state.root_view.master_eq_peaks().expect("boosted peaks");
    assert!((boosted[0] / flat_peaks[0] - 10.0_f32.powf(6.0 / 20.0)).abs() < 0.01);
    for preset in [
        GraphicEqPreset::Rock,
        GraphicEqPreset::Speech,
        GraphicEqPreset::Flat,
    ] {
        configure_next(&mut state, HostSettingsChange::MasterEq(preset.config())).expect("recall");
        observed(&mut state, &mut clock, 4);
        assert_eq!(state.settings.config().master_eq(), preset.config());
        assert!(state.root_view.master_eq_peaks().is_some());
    }
    let stream = state.stream.take();
    state.publish_root();
    assert_eq!(state.root_view.master_eq_peaks(), None);
    state.stream = stream;
    configure_next(
        &mut state,
        HostSettingsChange::MasterEq(GraphicEqConfig::default()),
    )
    .expect("off");
    observed(&mut state, &mut clock, 4);
    assert_eq!(state.root_view.master_eq_peaks(), None);
}
