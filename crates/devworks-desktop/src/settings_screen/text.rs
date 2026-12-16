//! What a person reads for each workspace setting: a short label and line, and its values in
//! words. The catalog keeps the full description, which the details of a row show.
use crate::units::{Measure, Number};
use devworks_core::settings::catalog::{SettingDescriptor, ValueKind};
use devworks_core::settings::view::Source;
use serde_json::Value;

struct Words {
    key: &'static str,
    label: &'static str,
    line: &'static str,
    number: Option<Number>,
}

const fn words(key: &'static str, label: &'static str, line: &'static str) -> Words {
    Words {
        key,
        label,
        line,
        number: None,
    }
}
const fn number(
    key: &'static str,
    label: &'static str,
    line: &'static str,
    measure: Measure,
) -> Words {
    Words {
        key,
        label,
        line,
        number: Some(Number::of(measure)),
    }
}

const WORDS: &[Words] = &[
    words(
        "power.keepAwake",
        "Keep the computer awake",
        "Prevents idle sleep while DevWorks is open.",
    ),
    words(
        "routing.tierMax.members",
        "Max",
        "For the hardest work. Its models take turns.",
    ),
    words(
        "routing.tierHigh.members",
        "High",
        "For demanding work. Its models take turns.",
    ),
    words(
        "routing.tierMid.members",
        "Mid",
        "For everyday work. Its models take turns.",
    ),
    words(
        "routing.tierLow.members",
        "Low",
        "For small, quick work. Its models take turns.",
    ),
    words(
        "routing.managedAuto",
        "DevWorks Auto for new sessions",
        "Picks a tier once, before the first reply.",
    ),
    words(
        "roles.workspaceCoordinator.instructions",
        "Workspace coordinator instructions",
        "Coordinates work across projects.",
    ),
    words(
        "roles.featureCoordinator.instructions",
        "Feature coordinator instructions",
        "Plans and coordinates one feature.",
    ),
    words(
        "roles.issueCoordinator.instructions",
        "Issue coordinator instructions",
        "Triages and coordinates one issue.",
    ),
    words(
        "roles.worker.instructions",
        "Implementation agent instructions",
        "Implements a task card.",
    ),
    words(
        "roles.codeReviewer.instructions",
        "Code review agent instructions",
        "Reviews the exact head. Always read-only.",
    ),
    words(
        "roles.planReviewer.instructions",
        "Plan review agent instructions",
        "Reviews the current plan and its acceptance criteria. Always read-only.",
    ),
    words(
        "roles.dreaming.instructions",
        "Dreaming agent instructions",
        "Consolidates Knowledge into proposals.",
    ),
    words(
        "roles.scheduled.instructions",
        "Scheduled agent instructions",
        "Runs a scheduled job.",
    ),
    words(
        "safety.accessProfile",
        "Agent access",
        "How far agents can reach with the tools you give them.",
    ),
    words("tools.shell", "Shell commands", "Let agents run programs."),
    words(
        "tools.processExecutables",
        "Programs agents may start",
        "Only a program named here can be launched.",
    ),
    words(
        "safety.reviewersReadOnly",
        "Code review agents are read-only",
        "Reviewers never receive write or edit tools.",
    ),
    words(
        "safety.protectMainBranch",
        "Main branch protection",
        "Main is never force-pushed. Other force-pushes need approval.",
    ),
    words(
        "safety.destructiveOperationGuard",
        "Destructive operation guard",
        "Stops whole-drive and repository deletion before it runs.",
    ),
    words(
        "tools.overrides",
        "Selected tools",
        "Turn individual DevWorks and add-on tools on or off.",
    ),
    words(
        "tools.webSearch",
        "Web search",
        "Let agents search the web.",
    ),
    words(
        "web.searchProvider",
        "Search provider",
        "The service that answers searches.",
    ),
    words(
        "web.searchCredential",
        "Search API key",
        "Kept in the OS secret store and sent only to the provider.",
    ),
    words(
        "tools.webFetch",
        "Web page fetching",
        "Let agents read pages and documentation.",
    ),
    number(
        "web.timeoutMs",
        "Web request time limit",
        "The longest one search or fetch may take.",
        Measure::Milliseconds,
    ),
    number(
        "web.fetchMaxRedirects",
        "Redirect limit",
        "The most redirects one fetch follows.",
        Measure::Count("redirects"),
    ),
    words(
        "web.fetchAllowPrivateNetwork",
        "Fetch from private networks",
        "Allow addresses on this machine and your network.",
    ),
    words(
        "packages.indexSources",
        "Add-on sources",
        "Signed indexes that list available add-ons.",
    ),
    words(
        "packages.connections",
        "Add-on connections",
        "Named services an installed add-on may reach.",
    ),
    number(
        "agents.maxSubagents",
        "Most subagents",
        "For each feature or issue coordinator.",
        Measure::Count("agents"),
    ),
    number(
        "agents.compactionThresholdPercent",
        "Compact context at",
        "How full a conversation gets before it is compacted.",
        Measure::Count("% full"),
    ),
    words(
        "watch.backupEnabled",
        "Backup check",
        "Checks unfinished watchers again, in case a result was missed.",
    ),
    number(
        "watch.backupIntervalMs",
        "Backup check interval",
        "How often the backup check runs.",
        Measure::Milliseconds,
    ),
    number(
        "watch.maxLifetimeMs",
        "Polling watcher lifetime",
        "The longest a polling watcher keeps checking.",
        Measure::Milliseconds,
    ),
    words(
        "repositories.baseDirectory",
        "Clone new repositories into",
        "Repositories you already have do not move.",
    ),
    words(
        "repositories.documentationDelivery",
        "After writing repository documentation",
        "Commits and pushes still get their normal review.",
    ),
    words(
        "containers.preferredRuntime",
        "Container runtime",
        "DevWorks never switches to another one by itself.",
    ),
    words(
        "github.credential",
        "GitHub credential",
        "Kept in the OS secret store. Git uses its own credentials.",
    ),
    words(
        "github.pollForChanges",
        "Watch for changes",
        "Tell agents about pushes, merges, reviews and checks.",
    ),
    words(
        "github.importOpenIssues",
        "Import open issues",
        "When a repository is connected, and as new ones are reported.",
    ),
    words(
        "github.syncLinkedIssueFields",
        "Receive linked issue updates",
        "Bring changes made on GitHub into DevWorks.",
    ),
    number(
        "github.issueTriageIntervalSeconds",
        "Issue triage interval",
        "The shortest wait between automatic triage runs.",
        Measure::Seconds,
    ),
    words(
        "delivery.autoMerge",
        "Auto-merge",
        "Merge once checks, review and approvals pass.",
    ),
    words(
        "delivery.releasePublishing",
        "Publish releases",
        "Whether agents can publish a prepared release.",
    ),
    words(
        "delivery.deployment",
        "Deploy",
        "Whether agents can deploy a prepared revision.",
    ),
    words(
        "delivery.finalPullRequestReview",
        "Review final pull requests",
        "Require review evidence for the exact head.",
    ),
    number(
        "delivery.maxReviewFixCycles",
        "Review rounds",
        "Lowers the limit of 5 for features and 3 for other pull requests.",
        Measure::Count("rounds"),
    ),
    number(
        "reviews.automationWaitSeconds",
        "Wait for the review bot",
        "After this, an in-app reviewer may take the round.",
        Measure::Seconds,
    ),
    number(
        "reviews.githubBotId",
        "GitHub review bot ID",
        "The bot's numeric actor ID. 0 uses an in-app reviewer.",
        Measure::Count(""),
    ),
    words(
        "delivery.mandatoryReview",
        "Independent local review",
        "Every feature task is reviewed once before it is integrated.",
    ),
    words(
        "knowledge.visionExtraction",
        "Read scanned documents",
        "Use a vision model when a page has no text.",
    ),
    words(
        "knowledge.visionModels",
        "Vision models",
        "With none chosen: the session's model, then the Low tier.",
    ),
    number(
        "knowledge.lessonRecurrenceThreshold",
        "A lesson becomes a rule after",
        "Separate events that showed the same lesson.",
        Measure::Count("events"),
    ),
    number(
        "knowledge.searchTokenBudget",
        "Search page size",
        "For an agent that names no size.",
        Measure::Count("tokens"),
    ),
    number(
        "knowledge.searchTokenBudgetMax",
        "Largest search page",
        "The most any person or agent may ask for.",
        Measure::Count("tokens"),
    ),
    Words {
        key: "storage.artifactQuotaBytes",
        label: "Storage limit per project",
        line: "Leave empty for no limit. Nothing is deleted to make room.",
        number: Some(Number {
            measure: Measure::Bytes,
            zero: Some("No limit"),
        }),
    },
    number(
        "storage.artifactMaxFileBytes",
        "Largest artifact file",
        "Larger files are refused.",
        Measure::Bytes,
    ),
    number(
        "diagnostics.logRetentionDays",
        "Keep diagnostic logs for",
        "Older records are removed every hour and at startup.",
        Measure::Count("days"),
    ),
    number(
        "diagnostics.logMaxRecords",
        "Most log records",
        "The oldest beyond this are removed.",
        Measure::Count("records"),
    ),
    number(
        "indexing.overlayRecordRetentionDays",
        "Keep ended ref overlays for",
        "Overlays in use are never removed.",
        Measure::Count("days"),
    ),
    number(
        "indexing.overlayRecordsKept",
        "Ended overlays always kept",
        "The newest ones in each repository, whatever their age.",
        Measure::Count("overlays"),
    ),
    words(
        "storage.backupPolicy",
        "Backups",
        "There is no automatic backup.",
    ),
    words(
        "storage.artifactLocation",
        "Artifact location",
        "Outside repositories and worktrees.",
    ),
    words(
        "storage.artifactRetention",
        "Artifact retention",
        "Age and storage pressure never remove an artifact.",
    ),
];

/// The catalog's choices in words.
const CHOICES: &[(&str, &str)] = &[
    ("full", "Full"),
    ("projectScope", "Project only"),
    ("none", "None"),
    ("brave", "Brave Search"),
    ("Stage", "Stage"),
    ("Commit", "Commit"),
    ("CommitAndPush", "Commit and push"),
    ("docker", "Docker"),
    ("podman", "Podman"),
    ("apple", "Apple"),
    ("Automatic", "Automatic"),
    ("AskMe", "Ask me"),
    ("Disabled", "Off"),
    ("manual", "Manual only"),
    ("applicationData", "Application data folder"),
    ("untilExplicitDeletion", "Until you delete it"),
];

fn of(key: &str) -> Option<&'static Words> {
    WORDS.iter().find(|w| w.key == key)
}
/// The label of a setting.
pub fn label(d: &SettingDescriptor) -> &'static str {
    of(d.key).map_or(d.label, |w| w.label)
}
/// One line on what a setting does.
pub fn line(key: &str) -> &'static str {
    of(key).map_or("", |w| w.line)
}
/// How a number setting is read and entered.
pub fn number_of(key: &str) -> Number {
    of(key)
        .and_then(|w| w.number)
        .unwrap_or(Number::of(Measure::Count("")))
}
pub fn choice(option: &str) -> &str {
    CHOICES
        .iter()
        .find(|(id, _)| *id == option)
        .map_or(option, |(_, text)| text)
}

/// A value in words, on one line.
pub fn value(d: &SettingDescriptor, v: &Value) -> String {
    let count = |n: usize, one: &str, many: &str| match n {
        0 => "None".to_owned(),
        1 => format!("1 {one}"),
        _ => format!("{n} {many}"),
    };
    let items = v.as_array().map_or(0, Vec::len);
    let text = match d.kind {
        ValueKind::Bool => match v.as_bool() {
            Some(true) => "On".into(),
            Some(false) => "Off".into(),
            None => v.to_string(),
        },
        ValueKind::Integer { .. } => v
            .as_i64()
            .map_or_else(|| v.to_string(), |n| number_of(d.key).show(n)),
        ValueKind::Choice(_) => choice(v.as_str().unwrap_or_default()).to_owned(),
        ValueKind::SecretRef => if v.get("secretRef").is_some() {
            "Stored"
        } else {
            "Not set"
        }
        .into(),
        ValueKind::ModelList => match v.as_array() {
            Some(a) if !a.is_empty() => a
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            _ => "None".into(),
        },
        ValueKind::ExecutableNames => count(items, "program", "programs"),
        ValueKind::ToolOverrides => {
            count(v.as_object().map_or(0, |o| o.len()), "choice", "choices")
        }
        ValueKind::PackageIndexSources => count(items, "source", "sources"),
        ValueKind::PackageConnections => count(items, "connection", "connections"),
        ValueKind::Directory | ValueKind::Instructions => v.as_str().unwrap_or_default().to_owned(),
    };
    let first = text.lines().next().unwrap_or_default();
    if first.chars().count() > 120 || first.len() < text.len() {
        format!("{}…", first.chars().take(120).collect::<String>())
    } else {
        text
    }
}

/// The layer a value comes from, with its revision.
pub fn source(s: &Source) -> String {
    match s {
        Source::Workspace { revision } => format!("Workspace (revision {revision})"),
        Source::Project { revision } => format!("Project (revision {revision})"),
        Source::Repository { revision } => format!("Repository (revision {revision})"),
        other => other.label().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::settings::catalog::{ScopeKind, catalog};

    #[test]
    fn every_workspace_setting_and_choice_has_words() {
        let settings = catalog().iter().filter(|d| d.allows(ScopeKind::Workspace));
        for d in settings.clone() {
            let found: Vec<&Words> = WORDS.iter().filter(|w| w.key == d.key).collect();
            let [w] = found.as_slice() else {
                panic!("{} has {} entries", d.key, found.len());
            };
            assert!(!w.line.is_empty() && !w.label.contains('('), "{}", d.key);
            let integer = matches!(d.kind, ValueKind::Integer { .. });
            assert_eq!(w.number.is_some(), integer, "{}", d.key);
            if let ValueKind::Choice(options) = d.kind {
                for o in options {
                    assert!(CHOICES.iter().any(|(id, _)| id == o), "{}: {o}", d.key);
                }
            }
            assert!(!value(d, &(d.default)()).is_empty(), "{}", d.key);
        }
        assert_eq!(WORDS.len(), settings.count(), "a key the workspace lacks");
        let mut labels: Vec<&str> = WORDS.iter().map(|w| w.label).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), WORDS.len(), "two settings share a label");
    }
}
