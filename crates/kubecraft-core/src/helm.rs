//! Helm CLI integration for Releases and Charts pages.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::error::CoreError;
use crate::resources::{ResourceCell, ResourceList, ResourceRow, Tone};

/// Lists Helm releases in every namespace using the installed `helm` binary.
pub fn releases(kubeconfig: Option<&Path>, context: &str) -> Result<ResourceList, CoreError> {
    let args = [
        "list",
        "--all-namespaces",
        "--all",
        "--output",
        "json",
        "--kube-context",
        context,
    ];
    let output = run_helm(&args, kubeconfig)?;
    parse_releases_json(&String::from_utf8_lossy(&output))
}

/// Lists configured Helm repositories for the Charts page.
pub fn charts(kubeconfig: Option<&Path>) -> Result<ResourceList, CoreError> {
    let output = run_helm(&["repo", "list", "--output", "json"], kubeconfig)?;
    let text = String::from_utf8_lossy(&output);
    if text.trim().is_empty() {
        return Ok(charts_list(Vec::new()));
    }
    parse_charts_json(&text)
}

fn run_helm(args: &[&str], kubeconfig: Option<&Path>) -> Result<Vec<u8>, CoreError> {
    let mut command = Command::new("helm");
    command.args(args);
    if let Some(path) = kubeconfig {
        command.env("KUBECONFIG", path);
    }
    let output = command
        .output()
        .map_err(|error| CoreError::Helm(format!("could not run helm: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.contains("no repositories") {
            return Ok(Vec::new());
        }
        return Err(CoreError::Helm(if stderr.is_empty() {
            "helm command failed".to_owned()
        } else {
            stderr
        }));
    }
    Ok(output.stdout)
}

fn parse_releases_json(text: &str) -> Result<ResourceList, CoreError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| CoreError::Helm(format!("invalid helm list output: {error}")))?;
    let items = value.as_array().cloned().unwrap_or_default();
    let mut rows: Vec<ResourceRow> = items
        .iter()
        .map(|item| {
            let name = string_field(item, "name");
            let namespace = string_field(item, "namespace");
            let revision = item
                .get("revision")
                .and_then(|value| {
                    value
                        .as_u64()
                        .map(|number| number.to_string())
                        .or_else(|| value.as_str().map(str::to_owned))
                })
                .unwrap_or_else(|| "—".to_owned());
            let updated = string_field(item, "updated");
            let status = string_field(item, "status");
            let chart = string_field(item, "chart");
            let app_version = string_field(item, "app_version");
            ResourceRow {
                name,
                namespace: Some(namespace),
                age: String::new(),
                cells: vec![
                    cell(revision, Tone::Normal),
                    cell(updated, Tone::Normal),
                    cell(status.clone(), helm_status_tone(&status)),
                    cell(chart, Tone::Normal),
                    cell(app_version, Tone::Normal),
                ],
                raw: item.clone(),
            }
        })
        .collect();
    rows.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Ok(ResourceList {
        columns: vec![
            "col-revision",
            "col-updated",
            "col-status",
            "col-chart",
            "col-app-version",
        ],
        namespaced: true,
        has_age: false,
        rows,
    })
}

fn parse_charts_json(text: &str) -> Result<ResourceList, CoreError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| CoreError::Helm(format!("invalid helm repo output: {error}")))?;
    let items = value.as_array().cloned().unwrap_or_default();
    let rows = items
        .iter()
        .map(|item| ResourceRow {
            name: string_field(item, "name"),
            namespace: None,
            age: String::new(),
            cells: vec![cell(string_field(item, "url"), Tone::Normal)],
            raw: item.clone(),
        })
        .collect();
    Ok(charts_list(rows))
}

fn charts_list(mut rows: Vec<ResourceRow>) -> ResourceList {
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    ResourceList {
        columns: vec!["col-url"],
        namespaced: false,
        has_age: false,
        rows,
    }
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("—")
        .to_owned()
}

fn cell(text: String, tone: Tone) -> ResourceCell {
    ResourceCell { text, tone }
}

fn helm_status_tone(status: &str) -> Tone {
    match status {
        "deployed" => Tone::Success,
        "failed" => Tone::Error,
        "pending-install" | "pending-upgrade" | "pending-rollback" => Tone::Warning,
        "superseded" | "uninstalled" => Tone::Muted,
        _ => Tone::Normal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_json_parses_rows_and_tones() {
        let data = r#"[
            {"name":"api","namespace":"payments","revision":"3","updated":"2026-12-20 10:00:00.000000 +0000 UTC","status":"deployed","chart":"api-1.2.0","app_version":"1.2.0"},
            {"name":"broken","namespace":"batch","revision":"1","updated":"2026-12-19 09:00:00.000000 +0000 UTC","status":"failed","chart":"job-0.1.0","app_version":"0.1.0"}
        ]"#;
        let list = parse_releases_json(data).expect("parses");
        assert!(list.namespaced);
        assert!(!list.has_age);
        assert_eq!(list.rows.len(), 2);
        assert_eq!(list.rows[0].name, "broken");
        assert_eq!(list.rows[0].namespace.as_deref(), Some("batch"));
        assert_eq!(list.rows[0].cells[2].tone, Tone::Error);
        assert_eq!(list.rows[1].cells[0].text, "3");
        assert_eq!(list.rows[1].cells[3].text, "api-1.2.0");
    }

    #[test]
    fn charts_json_parses_repos() {
        let list =
            parse_charts_json(r#"[{"name":"bitnami","url":"https://charts.bitnami.com/bitnami"}]"#)
                .expect("parses");
        assert!(!list.namespaced);
        assert_eq!(list.rows.len(), 1);
        assert_eq!(list.columns, vec!["col-url"]);
    }
}
