use super::*;

fn row(id: &str, source: &str, text: &str) -> ContextObservation {
    ContextObservation {
        id: id.into(),
        source: source.into(),
        text: text.into(),
        is_error: false,
        skill: false,
        recovery: None,
        resolved: None,
        recovery_read: false,
    }
}

#[test]
fn references_only_name_an_exact_visible_base_and_changed_bindings_get_full_text() {
    let text = "old file evidence".repeat(100);
    let changed = "changed file evidence".repeat(100);
    let input = vec![
        row("1", "old", &text),
        row("2", "old", &text),
        row("3", "new", &changed),
        row("4", "old", &text),
    ];
    let mut projected = input.clone();
    let policy = ContextPolicy {
        retrievable_references: true,
        ..Default::default()
    };
    let stats = render_observations(&policy, &mut projected);
    assert_eq!(stats.references, 2);
    for index in [1, 3] {
        let marker: Value = serde_json::from_str(&projected[index].text).unwrap();
        assert_eq!(marker["sameAsResult"], "1");
        assert_eq!(marker["sha256"], sha256_hex(projected[0].text.as_bytes()));
    }
    assert_eq!(projected[2].text, changed);
    let mut restored = input;
    render_observations(
        &ContextPolicy {
            version: 2,
            ..policy
        },
        &mut restored,
    );
    assert_eq!(restored[1].text, text);
}

#[test]
fn delta_reconstructs_unicode_against_the_visible_input() {
    let start = "αβ🌒".repeat(99);
    let old = format!("{start}prévious{start}");
    let new = format!("{start}😃{start}");
    let mut observations = [row("1", "source", &old), row("2", "source", &new)];
    let stats = render_observations(
        &ContextPolicy {
            deltas: true,
            ..Default::default()
        },
        &mut observations,
    );
    assert_eq!(stats.deltas, 1);
    let marker: Value = serde_json::from_str(&observations[1].text).unwrap();
    let mut result = old;
    let range = &marker["replaceUtf8Bytes"];
    result.replace_range(
        range[0].as_u64().unwrap() as usize..range[1].as_u64().unwrap() as usize,
        marker["with"].as_str().unwrap(),
    );
    assert_eq!(result, new);
    assert_eq!(marker["sha256"], sha256_hex(result.as_bytes()));
}

#[test]
fn skill_section_selection_preserves_new_guidance_and_selected_headings() {
    let intro = "Always retain this instruction. ".repeat(90);
    let skill = |last: &str| {
        json!({"result":{"kind":"artifacts.read","value":{"content":format!("# Rules\n{intro}\n# Review\nKeep review details\n# More\n{last}")}}}).to_string()
    };
    let mut input = [
        row("1", "skill-v1", &skill("old")),
        row("2", "skill-v1", &skill("changed")),
        row("3", "skill-v2", &skill("mandatory new version")),
    ];
    for r in &mut input {
        r.skill = true;
    }
    let stats = render_observations_for_task(
        &ContextPolicy {
            relevant_skill_sections: true,
            ..Default::default()
        },
        "review",
        &mut input,
    );
    assert_eq!(stats.section_selections, 1);
    let doc: Value = serde_json::from_str(&input[1].text).unwrap();
    let sections = &doc["skillObservation"]["result"]["value"]["content"]["markdownSections"];
    assert_eq!(sections[0]["baseSection"], 0);
    assert!(
        sections[1]["text"]
            .as_str()
            .unwrap()
            .contains("Keep review details")
    );
    assert!(sections[2]["text"].as_str().unwrap().contains("changed"));
    assert!(input[2].text.contains("mandatory new version"));
}

#[test]
fn compaction_and_summary_require_exact_recovery_and_keep_failures_and_rereads() {
    let text = "evidence".repeat(5000);
    let mut input = [
        row("1", "read", &text),
        row("2", "operation", &text),
        row("3", "failed", &text),
        row("4", "reread", &text),
    ];
    input[0].recovery = Some(json!({"authorizedRead":1}));
    input[1].recovery = Some(json!({"authorizedRead":2}));
    input[1].resolved = Some(json!({"state":"ObservedComplete"}));
    input[2].is_error = true;
    input[2].recovery = Some(json!(3));
    input[3].recovery_read = true;
    let stats = render_observations(
        &ContextPolicy {
            resolved_operation_summaries: true,
            compaction_timing: true,
            ..Default::default()
        },
        &mut input,
    );
    assert_eq!(
        (
            stats.compacted_results,
            stats.operation_summaries,
            stats.recovery_reads
        ),
        (1, 1, 1)
    );
    assert_eq!(stats.recovery_bytes, text.len());
    assert_eq!(&input[2].text, &text);
    assert_eq!(&input[3].text, &text);
}
