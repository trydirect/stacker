use super::checks::HealthChecker;
use super::models::{ComponentStatus, HealthCheckResponse};

/// Checks every dependency and returns the table. One entry point for the
/// startup log and `console debug health`: the public `/health_check` shows
/// only the overall status, this shows which service is down.
pub async fn dependency_report(checker: &HealthChecker) -> String {
    render_report(&checker.check_all().await)
}

/// A plain-text table of every dependency, credentials stripped.
pub fn render_report(health: &HealthCheckResponse) -> String {
    let mut names: Vec<&String> = health.components.keys().collect();
    names.sort();

    let mut out = format!(
        "\n🩺 Dependencies: {}\n  {:<16} {:<10} {:>8}  {}\n",
        status_label(&health.status).to_uppercase(),
        "COMPONENT",
        "STATUS",
        "TIME",
        "DETAILS"
    );
    for name in names {
        let component = &health.components[name];
        let time = component
            .response_time_ms
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| "-".to_string());

        let mut details: Vec<String> = component
            .details
            .iter()
            .flatten()
            .map(|(key, value)| match value {
                serde_json::Value::String(s) => format!("{key}={s}"),
                other => format!("{key}={other}"),
            })
            .collect();
        details.sort();
        if let Some(message) = &component.message {
            details.insert(0, message.clone());
        }

        out.push_str(&format!(
            "  {:<16} {:<10} {:>8}  {}\n",
            name,
            status_label(&component.status),
            time,
            strip_credentials(&details.join("  "))
        ));
    }
    out
}

fn status_label(status: &ComponentStatus) -> &'static str {
    match status {
        ComponentStatus::Healthy => "healthy",
        ComponentStatus::Degraded => "degraded",
        ComponentStatus::Unhealthy => "unhealthy",
    }
}

/// Drops `user:password@` from every `scheme://user:password@host` in `text`:
/// connection strings (AMQP, Redis) carry credentials and error messages can
/// repeat them.
fn strip_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        let (head, tail) = rest.split_at(pos + 3);
        out.push_str(head);
        let authority_end = tail
            .find(|c: char| {
                c == '/' || c == '?' || c == '#' || c.is_whitespace() || "\"'()<>".contains(c)
            })
            .unwrap_or(tail.len());
        let authority = &tail[..authority_end];
        match authority.rfind('@') {
            Some(at) => out.push_str(&authority[at + 1..]),
            None => out.push_str(authority),
        }
        rest = &tail[authority_end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::ComponentHealth;
    use std::collections::HashMap;

    #[test]
    fn report_lists_every_component_with_status_and_reason() {
        let mut health = HealthCheckResponse::new("1.0.0".to_string(), 1);
        health.add_component(
            "database".to_string(),
            ComponentHealth::healthy(12).with_details(HashMap::from([(
                "pool_size".to_string(),
                serde_json::json!(5),
            )])),
        );
        health.add_component(
            "dockerhub".to_string(),
            ComponentHealth::degraded("Docker Hub returned status: 404".to_string(), Some(352)),
        );

        let report = render_report(&health);

        assert!(report.contains("Dependencies: DEGRADED"), "{report}");
        let db = report
            .lines()
            .find(|l| l.contains("database"))
            .expect(&report);
        assert!(
            db.contains("healthy") && db.contains("12 ms") && db.contains("pool_size=5"),
            "{db}"
        );
        let hub = report
            .lines()
            .find(|l| l.contains("dockerhub"))
            .expect(&report);
        assert!(
            hub.contains("degraded") && hub.contains("returned status: 404"),
            "{hub}"
        );
    }

    #[test]
    fn report_never_prints_credentials_from_urls() {
        let password = "s3cret";
        let mut health = HealthCheckResponse::new("1.0.0".to_string(), 1);
        health.add_component(
            "rabbitmq".to_string(),
            ComponentHealth::degraded(
                format!("connect failed (amqp://guest:{password}@mq:5672/%2f)"), // # pragma: allowlist secret
                None,
            ),
        );

        let report = render_report(&health);

        assert!(!report.contains(password), "{report}");
        assert!(report.contains("amqp://mq:5672/%2f"), "{report}");
    }

    #[test]
    fn strip_credentials_keeps_plain_urls() {
        assert_eq!(
            strip_credentials("http://user:4100 and redis-host:6379"),
            "http://user:4100 and redis-host:6379"
        );
    }
}
