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

/// Load the latest point-in-time causal neural capability record at or before
/// `decision_ts` from `neural_jepa_capability.json` or
/// `neural_jepa_capabilities.jsonl` under `config_root`.
///
/// Missing or malformed files/lines are ignored so callers never panic or fail.
pub fn load_latest_neural_capability(
    config_root: &std::path::Path,
    decision_ts: i64,
) -> Option<NeuralCapabilityRecord> {
    let mut best: Option<NeuralCapabilityRecord> = None;
    let mut consider = |record: NeuralCapabilityRecord| {
        if record.available_ts <= decision_ts
            && record.decision_ts <= decision_ts
            && best.as_ref().is_none_or(|current| {
                (record.decision_ts, record.available_ts)
                    > (current.decision_ts, current.available_ts)
            })
        {
            best = Some(record);
        }
    };

    if let Ok(contents) = std::fs::read_to_string(config_root.join("neural_jepa_capability.json"))
        && let Ok(record) = parse_offline_capability(&contents)
    {
        consider(record);
    }

    if let Ok(contents) =
        std::fs::read_to_string(config_root.join("neural_jepa_capabilities.jsonl"))
    {
        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(record) = parse_offline_capability(trimmed) {
                consider(record);
            }
        }
    }

    best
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

    fn record_json(decision_ts: i64, available_ts: i64) -> String {
        valid()
            .replace(
                "\"decision_ts\":100",
                &format!("\"decision_ts\":{decision_ts}"),
            )
            .replace(
                "\"available_ts\":100",
                &format!("\"available_ts\":{available_ts}"),
            )
    }

    fn temp_test_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tr_strategy_neural_cap_{label}_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn load_latest_neural_capability_from_json_and_jsonl_respects_decision_ts() {
        let dir = temp_test_dir("json_and_jsonl");
        std::fs::write(
            dir.join("neural_jepa_capability.json"),
            record_json(150, 140),
        )
        .expect("write json");
        std::fs::write(
            dir.join("neural_jepa_capabilities.jsonl"),
            format!(
                "{}\n{}\n{{\"malformed\":true}}\n{}\n",
                record_json(120, 110),
                record_json(180, 175),
                record_json(250, 240),
            ),
        )
        .expect("write jsonl");

        let at_200 = load_latest_neural_capability(&dir, 200).expect("record <= 200");
        assert_eq!(at_200.decision_ts, 180);
        assert_eq!(at_200.available_ts, 175);

        let at_160 = load_latest_neural_capability(&dir, 160).expect("record <= 160");
        assert_eq!(at_160.decision_ts, 150);
        assert_eq!(at_160.available_ts, 140);

        // Future records relative to decision_ts are filtered out.
        assert!(load_latest_neural_capability(&dir, 100).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_latest_neural_capability_handles_missing_and_malformed_files() {
        let dir = temp_test_dir("missing_and_malformed");
        assert!(load_latest_neural_capability(&dir, 500).is_none());

        std::fs::write(dir.join("neural_jepa_capability.json"), "not valid json").expect("write");
        std::fs::write(
            dir.join("neural_jepa_capabilities.jsonl"),
            "bad line 1\n{\"schema_version\":\"wrong\"}\n",
        )
        .expect("write");
        assert!(load_latest_neural_capability(&dir, 500).is_none());

        // Non-causal record (available_ts > decision_ts) is rejected by parser and ignored.
        std::fs::write(
            dir.join("neural_jepa_capability.json"),
            record_json(100, 101),
        )
        .expect("write");
        assert!(load_latest_neural_capability(&dir, 500).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
