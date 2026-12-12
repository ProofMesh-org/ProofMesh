//! Offline gateway adapter. Only the local snapshot crosses stdin.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let nodes: Vec<pm_domain::ContributionNode> = serde_json::from_reader(std::io::stdin().lock())?;
    let weights = pm_service::live::settlement_weights(&nodes)
        .map_err(|err| format!("invalid contribution snapshot: {err:?}"))?;
    serde_json::to_writer(std::io::stdout().lock(), &weights)?;
    Ok(())
}
