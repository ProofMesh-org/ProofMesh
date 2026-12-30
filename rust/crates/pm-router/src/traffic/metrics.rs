use super::{Totals, Traffic, TrafficMode};
use std::fmt::Write;

impl Traffic {
    pub fn append_metrics(&self, output: &mut String) {
        if self.mode == TrafficMode::Off {
            return;
        }
        let rows = self.ledger.lock().unwrap().totals.clone();
        if rows.is_empty() {
            return;
        }
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        let mut counter = |metric: &str, help: &str, value: fn(&Totals) -> u64| {
            let name = format!("proofmesh_query_{metric}_total");
            writeln!(output, "# HELP {name} {help}").unwrap();
            writeln!(output, "# TYPE {name} counter").unwrap();
            for ((kind, member), totals) in &rows {
                let member = pm_domain::escape_prometheus_label(member);
                for (route, counts) in totals {
                    writeln!(
                        output,
                        "{name}{{kind=\"{kind}\",member=\"{member}\",route=\"{route}\"}} {}",
                        value(counts)
                    )
                    .unwrap();
                }
            }
        };
        counter(
            "requests",
            "Queries checked against the traffic budget.",
            |t| t.queries,
        );
        counter("body_bytes", "Response body bytes sent for queries.", |t| {
            t.bytes
        });
        counter("over_limit", "Queries exceeding the traffic budget.", |t| {
            t.exceeded
        });
        counter(
            "rejected",
            "Queries rejected by traffic enforcement.",
            |t| t.rejected,
        );
    }
}
