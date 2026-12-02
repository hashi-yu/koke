//! SARIF 2.1.0 rendering of a [`CheckReport`], for GitHub Code Scanning and other SARIF tools.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Serialize;

use crate::types::{CheckReport, Diagnostic, ReportWarning, RuleId, Severity, SourceSpan};

/// Every byte except RFC 3986 unreserved characters is encoded within a path segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifLog {
    #[serde(rename = "$schema")]
    pub schema: &'static str,
    pub version: &'static str,
    pub runs: Vec<SarifRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifRun {
    pub tool: SarifTool,
    pub column_kind: &'static str,
    pub results: Vec<SarifResult>,
    pub invocations: Vec<SarifInvocation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifTool {
    pub driver: SarifDriver,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifDriver {
    pub name: &'static str,
    pub version: &'static str,
    pub information_uri: &'static str,
    pub rules: Vec<SarifReportingDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifReportingDescriptor {
    pub id: &'static str,
    pub short_description: SarifMessage,
    pub default_configuration: SarifConfiguration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifConfiguration {
    pub level: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifInvocation {
    pub execution_successful: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_execution_notifications: Vec<SarifNotification>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifNotification {
    pub descriptor: SarifDescriptorReference,
    pub level: &'static str,
    pub message: SarifMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifDescriptorReference {
    pub id: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifResult {
    pub rule_id: &'static str,
    pub rule_index: usize,
    pub level: &'static str,
    pub message: SarifMessage,
    pub locations: Vec<SarifLocation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifMessage {
    pub text: String,
}

impl SarifMessage {
    /// SARIF 2.1.0 §3.11.5 reads `{n}` in `text` as a placeholder, so literal braces are doubled.
    fn plain(text: &str) -> Self {
        Self {
            text: text.replace('{', "{{").replace('}', "}}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifLocation {
    pub physical_location: SarifPhysicalLocation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifPhysicalLocation {
    pub artifact_location: SarifArtifactLocation,
    pub region: SarifRegion,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifArtifactLocation {
    pub uri: String,
}

/// One-based region. `end_column` is exclusive, like [`SourceSpan::end`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifRegion {
    pub start_line: usize,
    pub start_column: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_column: Option<usize>,
}

/// Renders `report` as a single-run SARIF 2.1.0 log.
#[must_use]
pub fn to_sarif(report: &CheckReport) -> SarifLog {
    SarifLog {
        schema: "https://json.schemastore.org/sarif-2.1.0.json",
        version: "2.1.0",
        runs: vec![SarifRun {
            tool: SarifTool {
                driver: SarifDriver {
                    name: "koke",
                    version: crate::version(),
                    information_uri: "https://github.com/hashi-yu/koke",
                    rules: RuleId::ALL.into_iter().map(rule_descriptor).collect(),
                },
            },
            column_kind: "unicodeCodePoints",
            results: report.diagnostics.iter().map(result).collect(),
            invocations: vec![SarifInvocation {
                execution_successful: true,
                tool_execution_notifications: report.warnings.iter().map(notification).collect(),
            }],
        }],
    }
}

fn rule_descriptor(rule: RuleId) -> SarifReportingDescriptor {
    let description = match rule {
        RuleId::BrokenLink => "Relative link, image, or heading anchor whose target is missing.",
        RuleId::StalePath => {
            "File path in inline code that Git history shows was renamed or deleted."
        }
        RuleId::StaleCommand => {
            "Command that runs a script, target, recipe, or binary the repository does not define."
        }
        RuleId::StaleEnv => {
            "Environment variable that Git history shows was removed from an env template."
        }
        RuleId::StaleSymbol => {
            "Code symbol in inline code whose definition Git history shows was removed."
        }
    };
    SarifReportingDescriptor {
        id: rule.as_str(),
        short_description: SarifMessage::plain(description),
        default_configuration: SarifConfiguration { level: "error" },
    }
}

fn result(diagnostic: &Diagnostic) -> SarifResult {
    let rule_index = RuleId::ALL
        .iter()
        .position(|&rule| rule == diagnostic.rule)
        .expect("RuleId::ALL lists every rule");
    SarifResult {
        rule_id: diagnostic.rule.as_str(),
        rule_index,
        level: match diagnostic.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        },
        message: SarifMessage::plain(&diagnostic.message),
        locations: vec![SarifLocation {
            physical_location: SarifPhysicalLocation {
                artifact_location: SarifArtifactLocation {
                    uri: diagnostic
                        .file
                        .as_str()
                        .split('/')
                        .map(|segment| utf8_percent_encode(segment, SEGMENT).to_string())
                        .collect::<Vec<_>>()
                        .join("/"),
                },
                region: region(diagnostic.span),
            },
        }],
    }
}

fn region(span: SourceSpan) -> SarifRegion {
    let (start, end) = (span.start, span.end);
    let has_end = (end.line, end.column) > (start.line, start.column);
    SarifRegion {
        start_line: start.line,
        start_column: start.column,
        end_line: has_end.then_some(end.line),
        end_column: has_end.then_some(end.column),
    }
}

fn notification(warning: &ReportWarning) -> SarifNotification {
    match warning {
        ReportWarning::ShallowGitHistory { message } => SarifNotification {
            descriptor: SarifDescriptorReference {
                id: "shallow-git-history",
            },
            level: "warning",
            message: SarifMessage::plain(message),
        },
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::types::{Evidence, HistoryState, LineCol, RepoPath};

    fn report(warnings: Vec<ReportWarning>, diagnostics: Vec<Diagnostic>) -> CheckReport {
        CheckReport {
            history_state: HistoryState::Complete,
            checked_files: 1,
            warnings,
            diagnostics,
        }
    }

    fn diagnostic(
        file: &str,
        rule: RuleId,
        start: (usize, usize),
        end: (usize, usize),
    ) -> Diagnostic {
        Diagnostic {
            file: RepoPath::parse(file).unwrap(),
            rule,
            severity: Severity::Error,
            span: SourceSpan {
                byte_start: 0,
                byte_end: 0,
                start: LineCol {
                    line: start.0,
                    column: start.1,
                },
                end: LineCol {
                    line: end.0,
                    column: end.1,
                },
            },
            message: format!("{rule} message"),
            evidence: Evidence::LinkTargetMissing {
                target: "x".to_owned(),
            },
            fix: None,
        }
    }

    fn sarif(report: &CheckReport) -> Value {
        serde_json::to_value(to_sarif(report)).unwrap()
    }

    #[test]
    fn clean_report_has_tool_metadata_and_no_results() {
        let log = sarif(&report(Vec::new(), Vec::new()));

        assert_eq!(
            log["$schema"],
            "https://json.schemastore.org/sarif-2.1.0.json"
        );
        assert_eq!(log["version"], "2.1.0");
        let runs = log["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run["columnKind"], "unicodeCodePoints");
        assert_eq!(run["results"], json!([]));
        assert_eq!(run["invocations"], json!([{"executionSuccessful": true}]));
        let driver = &run["tool"]["driver"];
        assert_eq!(driver["name"], "koke");
        assert_eq!(driver["version"], crate::version());
        assert_eq!(driver["informationUri"], "https://github.com/hashi-yu/koke");
        let rules = driver["rules"].as_array().unwrap();
        let ids: Vec<&str> = rules
            .iter()
            .map(|rule| rule["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "broken-link",
                "stale-path",
                "stale-command",
                "stale-env",
                "stale-symbol"
            ]
        );
        for rule in rules {
            assert_eq!(rule["defaultConfiguration"], json!({"level": "error"}));
            assert_ne!(rule["shortDescription"]["text"], "");
        }
    }

    #[test]
    fn diagnostics_of_every_rule_become_results() {
        let diagnostics = vec![
            diagnostic("README.md", RuleId::BrokenLink, (3, 5), (3, 16)),
            diagnostic("docs/guide.md", RuleId::StalePath, (1, 1), (1, 12)),
            diagnostic("README.md", RuleId::StaleCommand, (6, 1), (7, 3)),
            diagnostic("README.md", RuleId::StaleEnv, (9, 8), (9, 21)),
            diagnostic("docs/api.md", RuleId::StaleSymbol, (2, 3), (2, 18)),
        ];
        let log = sarif(&report(Vec::new(), diagnostics));
        let run = &log["runs"][0];
        let rules = run["tool"]["driver"]["rules"].as_array().unwrap();

        let expected = [
            ("broken-link", "README.md", [3, 5, 3, 16]),
            ("stale-path", "docs/guide.md", [1, 1, 1, 12]),
            ("stale-command", "README.md", [6, 1, 7, 3]),
            ("stale-env", "README.md", [9, 8, 9, 21]),
            ("stale-symbol", "docs/api.md", [2, 3, 2, 18]),
        ];
        let results = run["results"].as_array().unwrap();
        assert_eq!(results.len(), expected.len());
        for (result, (rule, uri, [start_line, start_column, end_line, end_column])) in
            results.iter().zip(expected)
        {
            assert_eq!(result["ruleId"], rule);
            let index = usize::try_from(result["ruleIndex"].as_u64().unwrap()).unwrap();
            assert_eq!(rules[index]["id"], rule);
            assert_eq!(result["level"], "error");
            assert_eq!(
                result["message"],
                json!({"text": format!("{rule} message")})
            );
            assert_eq!(
                result["locations"],
                json!([{"physicalLocation": {
                    "artifactLocation": {"uri": uri},
                    "region": {
                        "startLine": start_line,
                        "startColumn": start_column,
                        "endLine": end_line,
                        "endColumn": end_column,
                    },
                }}])
            );
        }
    }

    #[test]
    fn literal_braces_in_messages_are_doubled() {
        let mut diagnostic = diagnostic("a.md", RuleId::BrokenLink, (1, 1), (1, 2));
        diagnostic.message = "link target `missing{0}.md` does not exist".to_owned();
        let log = sarif(&report(
            vec![ReportWarning::ShallowGitHistory {
                message: "set {name} first".to_owned(),
            }],
            vec![diagnostic],
        ));
        let run = &log["runs"][0];
        assert_eq!(
            run["results"][0]["message"]["text"],
            "link target `missing{{0}}.md` does not exist"
        );
        assert_eq!(
            run["invocations"][0]["toolExecutionNotifications"][0]["message"]["text"],
            "set {{name}} first"
        );
    }

    #[test]
    fn warning_severity_maps_to_warning_level() {
        let mut warning = diagnostic("a.md", RuleId::BrokenLink, (1, 1), (1, 2));
        warning.severity = Severity::Warning;
        let log = sarif(&report(Vec::new(), vec![warning]));
        assert_eq!(log["runs"][0]["results"][0]["level"], "warning");
    }

    #[test]
    fn empty_span_omits_region_end() {
        let log = sarif(&report(
            Vec::new(),
            vec![diagnostic("a.md", RuleId::BrokenLink, (2, 4), (2, 4))],
        ));
        assert_eq!(
            log["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"],
            json!({"startLine": 2, "startColumn": 4})
        );
    }

    #[test]
    fn artifact_uris_percent_encode_each_segment() {
        let files = [
            ("my docs/read me.md", "my%20docs/read%20me.md"),
            ("a#b?c%d.md", "a%23b%3Fc%25d.md"),
            ("a:b/c-d_e.f~g.md", "a%3Ab/c-d_e.f~g.md"),
            (
                "ドキュメント/説明.md",
                "%E3%83%89%E3%82%AD%E3%83%A5%E3%83%A1%E3%83%B3%E3%83%88/%E8%AA%AC%E6%98%8E.md",
            ),
        ];
        let diagnostics = files
            .iter()
            .map(|(file, _)| diagnostic(file, RuleId::BrokenLink, (1, 1), (1, 2)))
            .collect();
        let log = sarif(&report(Vec::new(), diagnostics));

        let uris: Vec<&Value> = log["runs"][0]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| &result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"])
            .collect();
        let expected: Vec<Value> = files.iter().map(|(_, uri)| json!(uri)).collect();
        assert_eq!(uris, expected.iter().collect::<Vec<_>>());
    }

    #[test]
    fn shallow_history_warning_becomes_tool_notification() {
        let log = sarif(&report(
            vec![ReportWarning::ShallowGitHistory {
                message: "Git history is shallow".to_owned(),
            }],
            Vec::new(),
        ));
        assert_eq!(
            log["runs"][0]["invocations"],
            json!([{
                "executionSuccessful": true,
                "toolExecutionNotifications": [{
                    "descriptor": {"id": "shallow-git-history"},
                    "level": "warning",
                    "message": {"text": "Git history is shallow"},
                }],
            }])
        );
    }
}
