//! Contract tests for causal JEPA inputs used by any future salience learner.
//!
//! These tests intentionally exercise only the public API.  They do not add a
//! salience model; if a future implementation exposes learned weights, these
//! tests are the boundary it must preserve.

use tr_core::Bar;
use tr_strategy::{
    JepaState, completed_features, forecast, observe_completed, observe_completed_batch,
};

fn candles(count: usize) -> Vec<Bar> {
    (0..count)
        .map(|i| {
            let close = 100.0 + i as f64 * 0.2 + (i % 5) as f64 * 0.03;
            Bar::new(
                i as i64 * 2100,
                close - 0.1,
                close + 0.7,
                close - 0.6,
                close,
                100.0 + i as f64,
            )
        })
        .collect()
}
#[test]
fn future_candle_mutation_cannot_change_prior_salience_inputs() {
    let original = candles(48);
    let boundary = 32;
    let expected = completed_features(&original[..=boundary]).expect("completed feature vector");

    let mut changed = original.clone();
    changed[boundary + 1] = Bar::new(
        changed[boundary + 1].ts,
        1.0,
        50_000.0,
        0.01,
        45_000.0,
        99_999_999.0,
    );
    changed[boundary + 8] = Bar::new(
        changed[boundary + 8].ts,
        1.0,
        60_000.0,
        0.01,
        55_000.0,
        99_999_999.0,
    );

    assert_eq!(
        expected,
        completed_features(&changed[..=boundary]).expect("same completed prefix")
    );
}
#[test]
fn jepa_restart_serialization_preserves_inputs_forecast_and_state() {
    let input = candles(48);
    let mut before = JepaState::default();
    for end in 1..=32 {
        assert!(observe_completed(&mut before, &input[..=end]));
    }
    before.salience[0][0].weights[0] = 0.75;
    before.salience[0][0].confidence = 0.8;
    before.salience[0][0].observations = 12;
    let encoded = serde_json::to_vec(&before).expect("JEPA state must serialize");
    let mut after: JepaState = serde_json::from_slice(&encoded).expect("JEPA state must restore");

    assert_eq!(before.samples, after.samples);
    assert_eq!(before.mean_error, after.mean_error);
    assert_eq!(before.regime_bias, after.regime_bias);
    assert_eq!(before.salience[0][0].weights, after.salience[0][0].weights);
    assert_eq!(
        before.salience[0][0].confidence,
        after.salience[0][0].confidence
    );
    assert_eq!(
        before.salience[0][0].observations,
        after.salience[0][0].observations
    );
    let before_forecast = forecast(&before).expect("forecast before restart");
    let after_forecast = forecast(&after).expect("forecast after restart");
    for (left, right) in before_forecast
        .horizons
        .iter()
        .zip(after_forecast.horizons.iter())
    {
        assert!((left.predicted_return - right.predicted_return).abs() < 1.0e-12);
        assert!((left.salience_confidence - right.salience_confidence).abs() < 1.0e-12);
    }
    assert!(observe_completed(&mut after, &input[..=33]));

    let mut uninterrupted = before;
    assert!(observe_completed(&mut uninterrupted, &input[..=33]));
    let uninterrupted_forecast = forecast(&uninterrupted).expect("uninterrupted forecast");
    let resumed_forecast = forecast(&after).expect("resumed forecast");
    for (left, right) in uninterrupted_forecast
        .horizons
        .iter()
        .zip(resumed_forecast.horizons.iter())
    {
        assert!((left.predicted_return - right.predicted_return).abs() < 1.0e-12);
        assert!((left.salience_confidence - right.salience_confidence).abs() < 1.0e-12);
    }
}

#[test]
fn replay_and_paper_have_identical_salience_inputs_for_each_completed_bar() {
    let input = candles(48);
    let mut replay = JepaState::default();
    let mut paper = JepaState::default();

    for end in 1..=40 {
        let prefix = &input[..=end];
        let replay_features = completed_features(prefix).expect("replay features");
        let paper_features = completed_features(prefix).expect("paper features");
        assert_eq!(
            replay_features, paper_features,
            "salience input diverged at candle {end}"
        );
        assert!(observe_completed(&mut replay, prefix));
        assert!(observe_completed(&mut paper, prefix));
        assert_eq!(
            forecast(&replay),
            forecast(&paper),
            "forecast diverged at candle {end}"
        );
    }
}

#[test]
fn observe_completed_batch_matches_bar_by_bar_observe_completed_bit_for_bit() {
    let input = candles(96);
    let mut bar_by_bar = JepaState::default();
    let mut expected_observed = 0usize;
    for end in 0..input.len() {
        if observe_completed(&mut bar_by_bar, &input[..=end]) {
            expected_observed += 1;
        }
    }

    let mut batched = JepaState::default();
    let batch_observed = observe_completed_batch(&mut batched, &input);
    assert_eq!(batch_observed, expected_observed);
    assert_eq!(batched.samples, bar_by_bar.samples);
    assert_eq!(
        batched.mean_error.to_bits(),
        bar_by_bar.mean_error.to_bits()
    );
    assert_eq!(
        batched.regime_bias.to_bits(),
        bar_by_bar.regime_bias.to_bits()
    );
    assert_eq!(forecast(&batched), forecast(&bar_by_bar));
    assert_eq!(
        serde_json::to_vec(&batched).expect("serialize batched"),
        serde_json::to_vec(&bar_by_bar).expect("serialize bar_by_bar")
    );
}
