//! Offline contract for learned JEPA capability records.
//! This is validation only: it is never consulted by live/paper execution.
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct NeuralCapabilityRecord {
    pub schema_version: String,
    pub decision_ts: i64,
    pub available_ts: i64,
    pub latent_vector: Vec<f64>,
    pub capabilities: CapabilityHeads,
    pub provenance: CapabilityProvenance,
}

#[derive(Debug, Deserialize)]
pub struct CapabilityProvenance {
    pub source_db_sha256: String,
    pub encoder: String,
    pub target_encoder: String,
}

#[derive(Debug, Deserialize)]
pub struct CapabilityHeads {
    pub uncertainty: Vec<f64>,
    pub regime_logits: Vec<f64>,
    pub counterfactual: CounterfactualHeads,
}

#[derive(Debug, Deserialize)]
pub struct CounterfactualHeads {
    pub entry: f64,
    pub exit: f64,
    pub exposure_grid: f64,
    pub drawdown: f64,
}

pub fn parse_offline_capability(line: &str) -> Result<NeuralCapabilityRecord, String> {
    let record: NeuralCapabilityRecord =
        serde_json::from_str(line).map_err(|e| format!("invalid capability JSON: {e}"))?;
    if record.schema_version != "neural-jepa-capability-v1" {
        return Err("unsupported neural capability schema".into());
    }
    if record.decision_ts <= 0 || record.available_ts > record.decision_ts {
        return Err("capability timestamp is not point-in-time causal".into());
    }
    if record.latent_vector.is_empty()
        || record.capabilities.uncertainty.is_empty()
        || record.capabilities.regime_logits.len() != 3
    {
        return Err("capability vector dimensions are invalid".into());
    }
    if record.provenance.source_db_sha256.len() != 64
        || !record
            .provenance
            .source_db_sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
        || record.provenance.encoder != "NeuralJEPA"
        || record.provenance.target_encoder != "EMA(ContextEncoder)"
    {
        return Err("capability provenance is missing or invalid".into());
    }
    let mut values = record
        .latent_vector
        .iter()
        .copied()
        .chain(record.capabilities.uncertainty.iter().copied())
        .chain(record.capabilities.regime_logits.iter().copied())
        .chain([
            record.capabilities.counterfactual.entry,
            record.capabilities.counterfactual.exit,
            record.capabilities.counterfactual.exposure_grid,
            record.capabilities.counterfactual.drawdown,
        ]);
    if values.any(|v| !v.is_finite()) {
        return Err("capability contains non-finite value".into());
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid() -> String {
        r#"{"schema_version":"neural-jepa-capability-v1","decision_ts":100,"available_ts":100,"latent_vector":[0.1],"capabilities":{"uncertainty":[0.2],"regime_logits":[0.0,1.0,0.0],"counterfactual":{"entry":0.1,"exit":0.2,"exposure_grid":0.3,"drawdown":0.4}},"provenance":{"source_db_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","encoder":"NeuralJEPA","target_encoder":"EMA(ContextEncoder)"}}"#.into()
    }

    #[test]
    fn validates_causal_capability_record() {
        assert!(parse_offline_capability(&valid()).is_ok());
    }

    #[test]
    fn rejects_future_available_timestamp_and_nonfinite_values() {
        assert!(
            parse_offline_capability(
                &valid().replace("\"available_ts\":100", "\"available_ts\":101")
            )
            .is_err()
        );
        assert!(parse_offline_capability(&valid().replace("0.4", "NaN")).is_err());
        assert!(parse_offline_capability(&valid().replace("NeuralJEPA", "unknown")).is_err());
    }
}
