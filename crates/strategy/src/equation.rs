//! Safe evaluator for agent-authored [`EquationExpr`] values.
//!
//! The context is explicitly a completed 35-minute history.  Evaluation is
//! deterministic and causal: an expression at index `i` can only read
//! indices `<= i`.

use crate::agents::{EquationExpr, EquationRewrite};
use crate::equation_backtest::{
    EquationParameterBound, EquationSearchSpace, evaluate_equation_rewrites,
};
use crate::jepa::{JepaFeatures, JepaState, forecast};
use crate::model::{BacktestResult, StrategyParams};
use tr_core::Bar;

const EPSILON: f64 = 1.0e-12;

#[derive(Debug, Clone, Copy)]
pub struct EquationContext<'a> {
    pub features: &'a [JepaFeatures],
    pub candles: &'a [Bar],
}

/// Search-space metadata attached to every tunable literal/window in a rewrite.
/// `path` is a stable AST path (for example `entry_long.sma.window`).
#[derive(Debug, Clone, PartialEq)]
pub struct EquationParameterBounds {
    pub path: String,
    pub minimum: f64,
    pub maximum: f64,
    pub step: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EquationRewriteSpec {
    pub rewrite: EquationRewrite,
    pub parameters: Vec<EquationParameterBounds>,
}

/// Hard safety limits for the deterministic equation research loop.  The
/// generator is deliberately small enough to run inside the normal research
/// cycle while still testing more than one structure and more than one value
/// for every generated parameter.
pub const MAX_GENERATED_EQUATION_STRUCTURES: usize = 4;
pub const DEFAULT_MAX_EQUATION_CANDIDATES: usize = 96;
const MAX_EQUATION_WINDOW: usize = 128;

/// The result of generating and expanding JEPA equation proposals.  The
/// unexpanded structures are retained for telemetry/audit; `search_space` is
/// the exact set that must be replayed.
#[derive(Debug, Clone, PartialEq)]
pub struct GeneratedEquationSearch {
    pub structures: Vec<EquationRewrite>,
    pub search_space: EquationSearchSpace,
}

/// Generate materially different, bounded equation structures from causal
/// JEPA state and the current strategy parameters.
///
/// This is intentionally deterministic: equal state, parameters, and
/// identity produce byte-for-byte equivalent ASTs.  The generated language is
/// limited to features implemented by the existing equation backtester.
pub fn generate_equation_rewrites(
    state: &JepaState,
    base: &StrategyParams,
    strategy_id: impl AsRef<str>,
    parent_commit: impl AsRef<str>,
    data_manifest: impl AsRef<str>,
) -> Vec<EquationRewrite> {
    let identity = |name: &str,
                    rationale: &str,
                    entry_long: EquationExpr,
                    entry_short: EquationExpr,
                    exit: EquationExpr| {
        EquationRewrite {
            strategy_id: format!("{}::{name}", strategy_id.as_ref()),
            entry_long,
            entry_short: Some(entry_short),
            exit,
            rationale: rationale.into(),
            parent_commit: parent_commit.as_ref().into(),
            data_manifest: data_manifest.as_ref().into(),
        }
    };

    let forecast_bias = forecast(state)
        .and_then(|forecast| {
            forecast
                .horizons
                .first()
                .map(|horizon| horizon.predicted_return)
        })
        .unwrap_or(state.regime_bias)
        .clamp(-1.0, 1.0);
    let uncertainty = forecast(state)
        .map(|value| value.uncertainty)
        .unwrap_or(state.mean_error.abs())
        .clamp(0.0, 1.0);
    let threshold =
        (0.00025 + uncertainty * 0.0005 + forecast_bias.abs() * 0.00025).clamp(0.0001, 0.01);
    let exit_threshold = (threshold * 1.5).clamp(0.00015, 0.02);
    let fast = base.entry_ema_fast.clamp(2, 32);
    let slow = base.entry_ema_slow.max(fast + 1).min(96);
    let mean_window = base.efficiency_period.clamp(2, 32);
    let volume_window = base.vwap_window.clamp(2, 64);
    let atr_window = base.atr_period.clamp(2, 32);
    let multiplier = (base.volume_multiplier.clamp(0.9, 1.5) + forecast_bias * 0.1).clamp(0.5, 2.0);

    let trend = EquationExpr::Sub(
        Box::new(EquationExpr::Ema(
            Box::new(EquationExpr::Feature("return".into())),
            fast,
        )),
        Box::new(EquationExpr::Ema(
            Box::new(EquationExpr::Feature("return".into())),
            slow,
        )),
    );
    let trend_exit = EquationExpr::Sub(
        Box::new(EquationExpr::Constant(exit_threshold)),
        Box::new(EquationExpr::Abs(Box::new(EquationExpr::Lag(
            Box::new(EquationExpr::Feature("return".into())),
            1,
        )))),
    );

    let deviation = EquationExpr::Sub(
        Box::new(EquationExpr::Feature("return".into())),
        Box::new(EquationExpr::Sma(
            Box::new(EquationExpr::Feature("return".into())),
            mean_window,
        )),
    );
    let reversion_exit = EquationExpr::Sub(
        Box::new(EquationExpr::Abs(Box::new(deviation.clone()))),
        Box::new(EquationExpr::Constant(exit_threshold)),
    );

    let volume_edge = EquationExpr::Sub(
        Box::new(EquationExpr::Feature("volume".into())),
        Box::new(EquationExpr::Mul(
            Box::new(EquationExpr::Constant(multiplier)),
            Box::new(EquationExpr::Sma(
                Box::new(EquationExpr::Feature("volume".into())),
                volume_window,
            )),
        )),
    );
    let volume_exit = EquationExpr::Sub(
        Box::new(EquationExpr::Abs(Box::new(EquationExpr::Feature(
            "return".into(),
        )))),
        Box::new(EquationExpr::Constant(exit_threshold)),
    );

    let volatility = EquationExpr::Div(
        Box::new(EquationExpr::Atr(atr_window)),
        Box::new(EquationExpr::Feature("close".into())),
    );
    let volatility_exit = EquationExpr::Sub(
        Box::new(EquationExpr::Constant(exit_threshold)),
        Box::new(EquationExpr::Abs(Box::new(EquationExpr::Feature(
            "return".into(),
        )))),
    );

    let mut structures = vec![
        identity(
            "trend_spread",
            "JEPA trend-state proposal: causal EMA return spread with an independent invalidation threshold",
            EquationExpr::Add(
                Box::new(trend.clone()),
                Box::new(EquationExpr::Constant(threshold)),
            ),
            EquationExpr::Sub(
                Box::new(EquationExpr::Constant(-threshold)),
                Box::new(trend),
            ),
            trend_exit,
        ),
        identity(
            "mean_reversion",
            "JEPA mean-reversion proposal: return deviation from a causal rolling mean",
            EquationExpr::Sub(
                Box::new(EquationExpr::Constant(threshold)),
                Box::new(deviation.clone()),
            ),
            EquationExpr::Sub(
                Box::new(deviation.clone()),
                Box::new(EquationExpr::Constant(threshold)),
            ),
            reversion_exit,
        ),
        identity(
            "volume_confirmation",
            "JEPA participation proposal: volume surprise confirmed by independent return invalidation",
            EquationExpr::Add(
                Box::new(volume_edge.clone()),
                Box::new(EquationExpr::Constant(threshold)),
            ),
            EquationExpr::Sub(
                Box::new(EquationExpr::Constant(-threshold)),
                Box::new(volume_edge),
            ),
            volume_exit,
        ),
        identity(
            "volatility_regime",
            "JEPA volatility proposal: ATR-to-price expansion with a causal return exit",
            EquationExpr::Sub(
                Box::new(volatility.clone()),
                Box::new(EquationExpr::Constant(threshold)),
            ),
            EquationExpr::Sub(
                Box::new(EquationExpr::Constant(threshold)),
                Box::new(volatility),
            ),
            volatility_exit,
        ),
    ];

    // Rotate the deterministic order using only observed state.  This lets
    // JEPA salience affect proposal priority without allowing it to invent an
    // unbounded expression or read future candles.
    let rotation =
        (state.samples as usize).wrapping_add(forecast_bias.to_bits() as usize) % structures.len();
    structures.rotate_left(rotation);
    structures.truncate(MAX_GENERATED_EQUATION_STRUCTURES);
    structures
}

/// Derive one auditable bound for every constant/window in the generated ASTs.
/// Bounds are merged by stable AST path so the returned search space can hold
/// multiple structures while preserving each rewrite's parameter identity.
pub fn derive_equation_search_space(
    structures: &[EquationRewrite],
    max_candidates: usize,
) -> Result<GeneratedEquationSearch, String> {
    if structures.is_empty() {
        return Err("equation generation produced no structures".into());
    }
    if max_candidates == 0 {
        return Err("equation candidate limit must be positive".into());
    }
    let mut bounds: Vec<EquationParameterBound> = Vec::new();
    for rewrite in structures {
        rewrite.validate()?;
        for (path, value) in parameter_values(rewrite) {
            let candidate = parameter_bound(&path, value);
            if let Some(existing) = bounds.iter_mut().find(|bound| bound.path == path) {
                existing.min = existing.min.min(candidate.min);
                existing.max = existing.max.max(candidate.max);
                existing.step = existing.step.min(candidate.step);
            } else {
                bounds.push(candidate);
            }
        }
    }
    let mut candidates = Vec::new();
    for (index, rewrite) in structures.iter().enumerate() {
        let remaining_capacity = max_candidates.saturating_sub(candidates.len());
        let remaining_structures = structures.len() - index;
        let quota = remaining_capacity.div_ceil(remaining_structures).max(1);
        candidates.extend(expand_equation_candidates(rewrite, &bounds, quota)?);
        if candidates.len() >= max_candidates {
            break;
        }
    }
    if candidates.is_empty() {
        return Err("equation generation produced no parameter candidates".into());
    }
    Ok(GeneratedEquationSearch {
        structures: structures.to_vec(),
        search_space: EquationSearchSpace { bounds, candidates },
    })
}

/// Expand one rewrite into a deterministic, bounded Cartesian candidate set.
/// Every expanded candidate is a concrete AST and is therefore required to be
/// replayed; no untested parameter value is silently promoted.
pub fn expand_equation_candidates(
    rewrite: &EquationRewrite,
    bounds: &[EquationParameterBound],
    max_candidates: usize,
) -> Result<Vec<EquationRewrite>, String> {
    rewrite.validate()?;
    if max_candidates == 0 {
        return Ok(Vec::new());
    }
    let parameters = parameter_values(rewrite);
    let mut values = Vec::with_capacity(parameters.len());
    for (path, current) in &parameters {
        let bound = bounds
            .iter()
            .find(|bound| bound.path == *path)
            .ok_or_else(|| format!("missing search bound for {path}"))?;
        if !bound.min.is_finite()
            || !bound.max.is_finite()
            || !bound.step.is_finite()
            || bound.min > bound.max
            || bound.step <= 0.0
        {
            return Err(format!("invalid search bound for {path}"));
        }
        let mut candidates = Vec::new();
        let mut value = bound.min;
        while value <= bound.max + bound.step * 0.001 && candidates.len() < 64 {
            candidates.push(normalize_parameter(path, value));
            value += bound.step;
        }
        candidates.push(normalize_parameter(path, *current));
        candidates.sort_by(|a, b| a.total_cmp(b));
        candidates.dedup_by(|a, b| (*a - *b).abs() <= 1.0e-12);
        values.push(candidates);
    }

    let mut expanded = Vec::new();
    let mut selection = vec![0usize; values.len()];
    loop {
        let assignments = parameters
            .iter()
            .enumerate()
            .map(|(index, (path, _))| (path.as_str(), values[index][selection[index]]))
            .collect::<Vec<_>>();
        let mut candidate = rewrite.clone();
        apply_assignments(&mut candidate, &assignments);
        candidate.strategy_id = format!("{}::candidate-{}", rewrite.strategy_id, expanded.len());
        candidate.rationale = format!("{}; bounded causal parameter candidate", rewrite.rationale);
        candidate.validate()?;
        expanded.push(candidate);
        if expanded.len() >= max_candidates {
            break;
        }
        let mut advanced = false;
        for index in (0..selection.len()).rev() {
            if selection[index] + 1 < values[index].len() {
                selection[index] += 1;
                for following in selection.iter_mut().skip(index + 1) {
                    *following = 0;
                }
                advanced = true;
                break;
            }
        }
        if !advanced {
            break;
        }
    }
    Ok(expanded)
}

fn parameter_values(rewrite: &EquationRewrite) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    fn walk(expr: &EquationExpr, path: &str, out: &mut Vec<(String, f64)>) {
        match expr {
            EquationExpr::Constant(v) => out.push((format!("{path}.constant"), *v)),
            EquationExpr::Lag(inner, n) => {
                out.push((format!("{path}.lag.window"), *n as f64));
                walk(inner, &format!("{path}.lag"), out);
            }
            EquationExpr::Sma(inner, n) => {
                out.push((format!("{path}.sma.window"), *n as f64));
                walk(inner, &format!("{path}.sma"), out);
            }
            EquationExpr::Ema(inner, n) => {
                out.push((format!("{path}.ema.window"), *n as f64));
                walk(inner, &format!("{path}.ema"), out);
            }
            EquationExpr::Atr(n) => out.push((format!("{path}.atr.window"), *n as f64)),
            EquationExpr::Add(a, b)
            | EquationExpr::Sub(a, b)
            | EquationExpr::Mul(a, b)
            | EquationExpr::Div(a, b)
            | EquationExpr::Min(a, b)
            | EquationExpr::Max(a, b) => {
                walk(a, &format!("{path}.left"), out);
                walk(b, &format!("{path}.right"), out);
            }
            EquationExpr::Abs(inner) => walk(inner, &format!("{path}.abs"), out),
            EquationExpr::Feature(_) => {}
        }
    }
    walk(&rewrite.entry_long, "entry_long", &mut out);
    if let Some(e) = &rewrite.entry_short {
        walk(e, "entry_short", &mut out);
    }
    walk(&rewrite.exit, "exit", &mut out);
    out
}

fn parameter_bound(path: &str, value: f64) -> EquationParameterBound {
    if path.ends_with(".window") {
        let n = value.round().max(1.0) as usize;
        EquationParameterBound {
            path: path.into(),
            min: n.saturating_sub(2).max(1) as f64,
            max: (n + 2).min(MAX_EQUATION_WINDOW) as f64,
            step: 1.0,
        }
    } else {
        let span = (value.abs() * 0.5).max(0.0005);
        EquationParameterBound {
            path: path.into(),
            min: value - span,
            max: value + span,
            step: (span / 2.0).max(0.00025),
        }
    }
}

fn normalize_parameter(path: &str, value: f64) -> f64 {
    if path.ends_with(".window") {
        value.round().max(1.0).min(MAX_EQUATION_WINDOW as f64)
    } else {
        value
    }
}

fn apply_assignments(rewrite: &mut EquationRewrite, assignments: &[(&str, f64)]) {
    fn find(path: &str, a: &[(&str, f64)]) -> Option<f64> {
        a.iter().find(|(p, _)| *p == path).map(|(_, v)| *v)
    }
    fn walk(expr: &mut EquationExpr, path: &str, a: &[(&str, f64)]) {
        match expr {
            EquationExpr::Constant(v) => {
                if let Some(x) = find(&format!("{path}.constant"), a) {
                    *v = x;
                }
            }
            EquationExpr::Lag(inner, n) => {
                if let Some(x) = find(&format!("{path}.lag.window"), a) {
                    *n = x.round().max(1.0) as usize;
                }
                walk(inner, &format!("{path}.lag"), a);
            }
            EquationExpr::Sma(inner, n) => {
                if let Some(x) = find(&format!("{path}.sma.window"), a) {
                    *n = x.round().max(1.0) as usize;
                }
                walk(inner, &format!("{path}.sma"), a);
            }
            EquationExpr::Ema(inner, n) => {
                if let Some(x) = find(&format!("{path}.ema.window"), a) {
                    *n = x.round().max(1.0) as usize;
                }
                walk(inner, &format!("{path}.ema"), a);
            }
            EquationExpr::Atr(n) => {
                if let Some(x) = find(&format!("{path}.atr.window"), a) {
                    *n = x.round().max(1.0) as usize;
                }
            }
            EquationExpr::Add(a1, b)
            | EquationExpr::Sub(a1, b)
            | EquationExpr::Mul(a1, b)
            | EquationExpr::Div(a1, b)
            | EquationExpr::Min(a1, b)
            | EquationExpr::Max(a1, b) => {
                walk(a1, &format!("{path}.left"), a);
                walk(b, &format!("{path}.right"), a);
            }
            EquationExpr::Abs(inner) => walk(inner, &format!("{path}.abs"), a),
            EquationExpr::Feature(_) => {}
        }
    }
    walk(&mut rewrite.entry_long, "entry_long", assignments);
    if let Some(e) = &mut rewrite.entry_short {
        walk(e, "entry_short", assignments);
    }
    walk(&mut rewrite.exit, "exit", assignments);
}

/// Generate, expand, and causally replay all equation candidates through the
/// existing shared order-engine backtest API.
#[allow(clippy::too_many_arguments)]
pub fn generate_and_replay_equations(
    state: &JepaState,
    base: &StrategyParams,
    strategy_id: impl AsRef<str>,
    parent_commit: impl AsRef<str>,
    data_manifest: impl AsRef<str>,
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    max_candidates: usize,
) -> Result<
    (
        GeneratedEquationSearch,
        Vec<(EquationRewrite, BacktestResult)>,
    ),
    String,
> {
    let structures =
        generate_equation_rewrites(state, base, strategy_id, parent_commit, data_manifest);
    let generated = derive_equation_search_space(&structures, max_candidates)?;
    let results = evaluate_equation_rewrites(
        &generated.search_space,
        symbol,
        interval,
        candles,
        base,
        capital,
        allocation,
        slippage_bps,
        commission,
    )?;
    Ok((generated, results))
}

impl EquationRewriteSpec {
    pub fn validate(&self) -> Result<(), String> {
        self.rewrite.validate()?;
        for parameter in &self.parameters {
            if parameter.path.is_empty()
                || !parameter.minimum.is_finite()
                || !parameter.maximum.is_finite()
                || !parameter.step.is_finite()
                || parameter.minimum > parameter.maximum
                || parameter.step <= 0.0
            {
                return Err(format!(
                    "invalid equation parameter bounds: {}",
                    parameter.path
                ));
            }
        }
        let mut required = Vec::new();
        collect_parameters("entry_long", &self.rewrite.entry_long, &mut required);
        if let Some(entry_short) = &self.rewrite.entry_short {
            collect_parameters("entry_short", entry_short, &mut required);
        }
        collect_parameters("exit", &self.rewrite.exit, &mut required);
        for path in required {
            if !self.parameters.iter().any(|p| p.path == path) {
                return Err(format!(
                    "equation parameter is not in optimization search: {path}"
                ));
            }
        }
        Ok(())
    }
}

fn collect_parameters(prefix: &str, expression: &EquationExpr, output: &mut Vec<String>) {
    match expression {
        EquationExpr::Constant(_) => output.push(format!("{prefix}.constant")),
        EquationExpr::Lag(inner, _) => {
            output.push(format!("{prefix}.lag.window"));
            collect_parameters(&format!("{prefix}.lag"), inner, output);
        }
        EquationExpr::Sma(inner, _) => {
            output.push(format!("{prefix}.sma.window"));
            collect_parameters(&format!("{prefix}.sma"), inner, output);
        }
        EquationExpr::Ema(inner, _) => {
            output.push(format!("{prefix}.ema.window"));
            collect_parameters(&format!("{prefix}.ema"), inner, output);
        }
        EquationExpr::Atr(_) => output.push(format!("{prefix}.atr.window")),
        EquationExpr::Add(a, b)
        | EquationExpr::Sub(a, b)
        | EquationExpr::Mul(a, b)
        | EquationExpr::Div(a, b)
        | EquationExpr::Min(a, b)
        | EquationExpr::Max(a, b) => {
            collect_parameters(&format!("{prefix}.left"), a, output);
            collect_parameters(&format!("{prefix}.right"), b, output);
        }
        EquationExpr::Abs(inner) => collect_parameters(&format!("{prefix}.abs"), inner, output),
        EquationExpr::Feature(_) => {}
    }
}

impl<'a> EquationContext<'a> {
    /// Creates a context whose final feature and candle are the same completed
    /// 35-minute observation.  Empty or mismatched histories are rejected.
    pub fn new(features: &'a [JepaFeatures], candles: &'a [Bar]) -> Result<Self, String> {
        if features.is_empty() || candles.is_empty() || features.len() != candles.len() {
            return Err("equation context requires equal, non-empty completed histories".into());
        }
        if candles.windows(2).any(|w| w[0].ts >= w[1].ts) {
            return Err("equation context candles must be strictly chronological".into());
        }
        if !features
            .iter()
            .all(|f| f.values.iter().all(|v| v.is_finite()))
        {
            return Err("equation context contains non-finite features".into());
        }
        if !candles.iter().all(|b| {
            b.open.is_finite()
                && b.high.is_finite()
                && b.low.is_finite()
                && b.close.is_finite()
                && b.volume.is_finite()
        }) {
            return Err("equation context contains non-finite candles".into());
        }
        Ok(Self { features, candles })
    }

    pub fn evaluate(&self, expression: &EquationExpr) -> Result<f64, String> {
        expression.validate(0)?;
        self.evaluate_at(expression, self.features.len() - 1)
    }

    /// Evaluate at a completed-candle index using the same feature-aware AST
    /// semantics as [`Self::evaluate`].
    pub fn evaluate_at_completed(
        &self,
        expression: &EquationExpr,
        index: usize,
    ) -> Result<f64, String> {
        expression.validate(0)?;
        if index >= self.features.len() {
            return Err("equation completed-candle index is out of range".into());
        }
        self.evaluate_at(expression, index)
    }

    /// Validates and evaluates a complete JEPA rewrite.  Callers must provide
    /// bounds for every literal/window so the rewrite is searchable and can be
    /// included in the caller's causal backtest manifest.
    pub fn evaluate_rewrite(
        &self,
        spec: &EquationRewriteSpec,
    ) -> Result<(f64, Option<f64>, f64), String> {
        spec.validate()?;
        Ok((
            self.evaluate(&spec.rewrite.entry_long)?,
            spec.rewrite
                .entry_short
                .as_ref()
                .map(|e| self.evaluate(e))
                .transpose()?,
            self.evaluate(&spec.rewrite.exit)?,
        ))
    }

    fn evaluate_at(&self, expression: &EquationExpr, index: usize) -> Result<f64, String> {
        let value = match expression {
            EquationExpr::Feature(name) => self.feature(name, index)?,
            EquationExpr::Constant(value) => *value,
            EquationExpr::Add(a, b) => self.evaluate_at(a, index)? + self.evaluate_at(b, index)?,
            EquationExpr::Sub(a, b) => self.evaluate_at(a, index)? - self.evaluate_at(b, index)?,
            EquationExpr::Mul(a, b) => self.evaluate_at(a, index)? * self.evaluate_at(b, index)?,
            EquationExpr::Div(a, b) => {
                let denominator = self.evaluate_at(b, index)?;
                if denominator.abs() <= EPSILON {
                    return Err("equation division by zero".into());
                }
                self.evaluate_at(a, index)? / denominator
            }
            EquationExpr::Min(a, b) => self.evaluate_at(a, index)?.min(self.evaluate_at(b, index)?),
            EquationExpr::Max(a, b) => self.evaluate_at(a, index)?.max(self.evaluate_at(b, index)?),
            EquationExpr::Abs(inner) => self.evaluate_at(inner, index)?.abs(),
            EquationExpr::Lag(inner, window) => {
                let prior = index
                    .checked_sub(*window)
                    .ok_or("equation lag exceeds available history")?;
                self.evaluate_at(inner, prior)?
            }
            EquationExpr::Sma(inner, window) => self.average(inner, index, *window)?,
            EquationExpr::Ema(inner, window) => {
                if *window == 0 {
                    return Err("equation EMA window must be positive".into());
                }
                let start = index
                    .checked_sub(window.saturating_sub(1))
                    .ok_or("equation EMA exceeds available history")?;
                let alpha = 2.0 / (*window as f64 + 1.0);
                let mut ema = self.evaluate_at(inner, start)?;
                for position in (start + 1)..=index {
                    ema = alpha * self.evaluate_at(inner, position)? + (1.0 - alpha) * ema;
                }
                ema
            }
            EquationExpr::Atr(window) => self.atr(index, *window)?,
        };
        value
            .is_finite()
            .then_some(value)
            .ok_or_else(|| "equation produced a non-finite value".into())
    }

    fn average(
        &self,
        expression: &EquationExpr,
        index: usize,
        window: usize,
    ) -> Result<f64, String> {
        let start = index
            .checked_sub(window.saturating_sub(1))
            .ok_or("equation SMA exceeds available history")?;
        let mut sum = 0.0;
        for position in start..=index {
            sum += self.evaluate_at(expression, position)?;
        }
        Ok(sum / window as f64)
    }

    fn feature(&self, name: &str, index: usize) -> Result<f64, String> {
        let values = &self.features[index].values;
        let value = match name {
            "return" | "log_return" => values[0],
            "range_atr" => values[1],
            "body_atr" => values[2],
            "upper_wick_atr" => values[3],
            "lower_wick_atr" => values[4],
            "close_location" => values[5],
            "volume_zscore" => values[6],
            "channel_position" => values[7],
            "ema_spread" | "ema_spread_atr" => values[8],
            "vwap_displacement" | "vwap_displacement_atr" => values[9],
            "efficiency" => values[10],
            "close" => self.candles[index].close,
            "open" => self.candles[index].open,
            "high" => self.candles[index].high,
            "low" => self.candles[index].low,
            "volume" => self.candles[index].volume,
            _ => return Err(format!("unsupported equation feature: {name}")),
        };
        Ok(value)
    }

    fn atr(&self, index: usize, window: usize) -> Result<f64, String> {
        if window == 0 {
            return Err("equation ATR window must be positive".into());
        }
        if index == 0 || index + 1 < window {
            return Err("equation ATR exceeds available history".into());
        }
        let start = index + 1 - window;
        let mut total = 0.0;
        for position in start..=index {
            let current = &self.candles[position];
            let range = if position == 0 {
                current.high - current.low
            } else {
                let previous = &self.candles[position - 1];
                (current.high - current.low)
                    .max((current.high - previous.close).abs())
                    .max((current.low - previous.close).abs())
            };
            total += range.max(0.0);
        }
        Ok((total / window as f64).max(EPSILON))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jepa::JepaRegime;

    fn context() -> EquationContext<'static> {
        let bars = Box::leak(
            (0..5)
                .map(|i| {
                    Bar::new(
                        i,
                        10.0 + i as f64,
                        12.0 + i as f64,
                        9.0 + i as f64,
                        11.0 + i as f64,
                        100.0,
                    )
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let features = Box::leak(
            (0..5)
                .map(|i| JepaFeatures {
                    values: [i as f64, 2.0, 3.0, 4.0, 5.0, 0.5, 1.0, 0.2, 0.3, 0.4, 0.5],
                    regime: JepaRegime::Trend,
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        EquationContext::new(features, bars).unwrap()
    }

    #[test]
    fn evaluates_arithmetic_and_rolling_operators() {
        let context = context();
        let expression = EquationExpr::Add(
            Box::new(EquationExpr::Sma(
                Box::new(EquationExpr::Feature("return".into())),
                3,
            )),
            Box::new(EquationExpr::Lag(
                Box::new(EquationExpr::Feature("close".into())),
                1,
            )),
        );
        assert!((context.evaluate(&expression).unwrap() - 17.0).abs() < 1e-9);
    }

    #[test]
    fn rejects_bad_features_division_and_insufficient_history() {
        let context = context();
        assert!(
            context
                .evaluate(&EquationExpr::Feature("future_price".into()))
                .is_err()
        );
        assert!(
            context
                .evaluate(&EquationExpr::Div(
                    Box::new(EquationExpr::Constant(1.0)),
                    Box::new(EquationExpr::Constant(0.0))
                ))
                .is_err()
        );
        assert!(
            context
                .evaluate(&EquationExpr::Lag(
                    Box::new(EquationExpr::Feature("close".into())),
                    9
                ))
                .is_err()
        );
    }

    #[test]
    fn atr_is_causal_and_finite() {
        let context = context();
        let value = context.evaluate(&EquationExpr::Atr(3)).unwrap();
        assert!(value.is_finite() && value > 0.0);
    }

    fn replay_bars(count: usize) -> Vec<Bar> {
        (0..count)
            .map(|index| {
                let drift = (index as f64 * 0.15) + ((index % 7) as f64 * 0.03);
                let close = 100.0 + drift;
                Bar::new(
                    index as i64 * 2100,
                    close - 0.2,
                    close + 0.8,
                    close - 0.9,
                    close,
                    100.0 + (index % 9) as f64 * 4.0,
                )
            })
            .collect()
    }

    #[test]
    fn jepa_generator_is_deterministic_and_structurally_diverse() {
        let state = JepaState::default();
        let base = StrategyParams::default();
        let first = generate_equation_rewrites(&state, &base, "cycle", "commit", "five-day-35m");
        let second = generate_equation_rewrites(&state, &base, "cycle", "commit", "five-day-35m");
        assert_eq!(first, second);
        assert_eq!(first.len(), MAX_GENERATED_EQUATION_STRUCTURES);
        assert!(
            first
                .windows(2)
                .all(|pair| pair[0].entry_long != pair[1].entry_long)
        );
        assert!(first.iter().all(|rewrite| rewrite.validate().is_ok()));
    }

    #[test]
    fn expansion_binds_and_varies_every_generated_parameter() {
        let structures = generate_equation_rewrites(
            &JepaState::default(),
            &StrategyParams::default(),
            "cycle",
            "commit",
            "five-day-35m",
        );
        let generated = derive_equation_search_space(&structures, 96).unwrap();
        assert!(!generated.search_space.bounds.is_empty());
        assert_eq!(generated.search_space.candidates.len(), 96);
        assert!(
            generated
                .search_space
                .candidates
                .iter()
                .all(|candidate| candidate.validate().is_ok())
        );
        assert!(
            generated
                .search_space
                .candidates
                .iter()
                .map(|candidate| candidate
                    .strategy_id
                    .split("::candidate-")
                    .next()
                    .unwrap_or_default())
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                >= MAX_GENERATED_EQUATION_STRUCTURES
        );
        assert!(
            generated
                .search_space
                .candidates
                .iter()
                .map(|candidate| format!("{candidate:?}"))
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                > MAX_GENERATED_EQUATION_STRUCTURES
        );
    }

    #[test]
    fn generated_candidates_are_replayed_through_existing_causal_api() {
        let bars = replay_bars(96);
        let (generated, evaluations) = generate_and_replay_equations(
            &JepaState::default(),
            &StrategyParams::default(),
            "cycle",
            "commit",
            "five-day-35m",
            "BTCUSDT",
            35,
            &bars,
            1_000.0,
            0.5,
            1.0,
            0.0006,
            24,
        )
        .unwrap();
        assert_eq!(evaluations.len(), generated.search_space.candidates.len());
        assert_eq!(evaluations.len(), 24);
        assert!(evaluations.iter().all(|(_, result)| result.interval == 35));
    }
}
