//! Request-local projections of exact tool observations. The saved context is always the
//! original. A reference to another result in this request can only target a full result.
use crate::fingerprint::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextPolicy {
    pub version: u32,
    pub retrievable_references: bool,
    pub deltas: bool,
    pub relevant_skill_sections: bool,
    pub resolved_operation_summaries: bool,
    pub stable_cache_prefixes: bool,
    pub compaction_timing: bool,
}

impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            version: 1,
            retrievable_references: false,
            deltas: false,
            relevant_skill_sections: false,
            resolved_operation_summaries: false,
            stable_cache_prefixes: false,
            compaction_timing: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ContextObservation {
    /// Unique result locator visible to the model.
    pub id: String,
    /// Tool identity and exact argument binding.
    pub source: String,
    pub text: String,
    pub is_error: bool,
    pub skill: bool,
    /// Authorized recipe for reopening the exact historical observation.
    pub recovery: Option<Value>,
    /// Verified successful terminal state (never an unresolved receipt).
    pub resolved: Option<Value>,
    pub recovery_read: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextDelivery {
    pub policy: ContextPolicy,
    pub original_bytes: usize,
    pub delivered_bytes: usize,
    pub references: usize,
    pub deltas: usize,
    pub section_selections: usize,
    pub operation_summaries: usize,
    pub compacted_results: usize,
    pub cache_prefix_selected: bool,
    /// Counts on the latest exchange, so summation over requests doesn't count history again.
    pub recovery_reads: usize,
    pub recovery_bytes: usize,
    pub unavailable_results: usize,
    pub refetch_reads: usize,
    pub refetch_bytes: usize,
}

/// Use only complete UTF-8 character boundaries. Offsets refer to the exact base bytes,
/// including whitespace. Keep both ends for one splice, including pure deletion.
fn splice(base: &str, current: &str, base_id: &str) -> Value {
    let prefix: usize = base
        .chars()
        .zip(current.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    let suffix: usize = base[prefix..]
        .chars()
        .rev()
        .zip(current[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    json!({"baseResult":base_id,"baseSha256":sha256_hex(base.as_bytes()),
        "replaceUtf8Bytes":[prefix,base.len()-suffix],"with":&current[prefix..current.len()-suffix],
        "sha256":sha256_hex(current.as_bytes())})
}

fn markdown_parts(text: &str) -> Vec<&str> {
    let mut starts = vec![0];
    for (index, _) in text.match_indices("\n#") {
        starts.push(index + 1);
    }
    starts.push(text.len());
    starts.windows(2).map(|w| &text[w[0]..w[1]]).collect()
}

// Bound the supported envelopes to the shapes the selected tools return. Arbitrary strings
// elsewhere in the result (including provenance or instructions) are never substituted.
const MARKDOWN_PATHS: &[&str] = &["/result/value/content", "/result/source/text", "/content"];

fn markdown(text: &str) -> Option<(Value, &'static str)> {
    let value: Value = serde_json::from_str(text).ok()?;
    let path = MARKDOWN_PATHS
        .iter()
        .copied()
        .find(|path| value.pointer(path).and_then(Value::as_str).is_some())?;
    Some((value, path))
}

fn skill_sections(
    base: Option<(&str, &str)>,
    result: &ContextObservation,
    task: &str,
) -> Option<Value> {
    let envelope = markdown(&result.text);
    let current = envelope
        .as_ref()
        .and_then(|(v, path)| v.pointer(path)?.as_str())
        .unwrap_or(&result.text);
    if !current.contains("\n#") {
        return None;
    }
    let previous = base.and_then(|(id, text)| {
        let raw = if let Some((_, path)) = &envelope {
            let (v, previous_path) = markdown(text)?;
            if path != &previous_path {
                return None;
            }
            v.pointer(path)?.as_str()?.to_owned()
        } else {
            text.to_owned()
        };
        Some((id, raw))
    });
    let (id, base) = previous?;
    let replacement = sections(&base, current, id, task)?;
    if let Some((mut v, path)) = envelope {
        *v.pointer_mut(path)? = replacement;
        Some(json!({"skillObservation":v,"sha256":sha256_hex(result.text.as_bytes())}))
    } else {
        Some(replacement)
    }
}
/// Select changed markdown sections verbatim and refer only to identical sections in the
/// visible base. The introduction and instructions under every heading remain reconstructible.
fn sections(base: &str, current: &str, base_id: &str, task: &str) -> Option<Value> {
    let previous = markdown_parts(base);
    let current_parts = markdown_parts(current);
    if current_parts.len() < 2 {
        return None;
    }
    let lookup: BTreeMap<_, _> = previous
        .into_iter()
        .enumerate()
        .map(|(i, s)| (s, i))
        .collect();
    let words: BTreeSet<_> = task
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 3)
        .map(str::to_lowercase)
        .collect();
    let encoded: Vec<_> = current_parts
        .into_iter()
        .map(|section| {
            let relevant = section.lines().next().is_some_and(|heading| {
                heading
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|w| words.contains(&w.to_lowercase()))
            });
            match lookup.get(section) {
                Some(index) if !relevant => json!({"baseSection":index}),
                _ => json!({"text":section}),
            }
        })
        .collect();
    Some(
        json!({"baseResult":base_id,"baseSha256":sha256_hex(base.as_bytes()),
        "sha256":sha256_hex(current.as_bytes()),"markdownSections":encoded}),
    )
}

pub fn render_observations(
    policy: &ContextPolicy,
    observations: &mut [ContextObservation],
) -> ContextDelivery {
    render_observations_for_task(policy, "", observations)
}

pub fn render_observations_for_task(
    policy: &ContextPolicy,
    task: &str,
    observations: &mut [ContextObservation],
) -> ContextDelivery {
    let total = observations.iter().map(|r| r.text.len()).sum();
    let mut stats = ContextDelivery {
        policy: *policy,
        original_bytes: total,
        delivered_bytes: total,
        ..Default::default()
    };
    if policy.version != 1 {
        return stats;
    }
    if let Some(last) = observations.last()
        && last.recovery_read
        && last.is_error
    {
        // This request starts again from the full authorized observations. Never use an
        // unresolved reference as the basis for another projection.
        stats.recovery_reads = 1;
        return stats;
    }
    // Keep full bases only. A marker can never refer to another marker.
    let mut bases: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut ids = BTreeSet::new();
    if observations.iter().any(|r| !ids.insert(r.id.as_str())) {
        return stats;
    }
    let count = observations.len();
    for (index, r) in observations.iter_mut().enumerate() {
        if index + 1 == count && r.recovery_read {
            stats.recovery_reads += 1;
            stats.recovery_bytes += r.text.len();
        }
        if r.is_error || r.recovery_read {
            bases.remove(&r.source);
            continue;
        }
        let base = bases.get(&r.source);
        let historical = index + 1 < count;
        let digest = || sha256_hex(r.text.as_bytes());
        let mut candidate = None;
        if policy.resolved_operation_summaries
            && historical
            && let (Some(summary), Some(recovery)) = (&r.resolved, &r.recovery)
        {
            candidate = Some((
                json!({"resolved":summary,"readExact":recovery,"sha256":digest()}),
                &mut stats.operation_summaries,
            ));
        } else if policy.retrievable_references
            && let Some((id, text)) = base
            && text == &r.text
        {
            candidate = Some((
                json!({"sameAsResult":id,"sha256":digest()}),
                &mut stats.references,
            ));
        } else if policy.relevant_skill_sections
            && r.skill
            && let Some(selection) =
                skill_sections(base.map(|(id, text)| (id.as_str(), text.as_str())), r, task)
        {
            candidate = Some((selection, &mut stats.section_selections));
        } else if policy.deltas
            && let Some((id, text)) = base
        {
            candidate = Some((splice(text, &r.text, id), &mut stats.deltas));
        }
        if candidate.is_none()
            && historical
            && let Some(recovery) = &r.recovery
        {
            // Preserve the most recent full answer and every explicit recovery read. Under
            // pressure compact oldest results first until the low-water mark is reached.
            if policy.compaction_timing && stats.delivered_bytes > 32 * 1024 {
                candidate = Some((
                    json!({"compactedResult":r.id,"sha256":digest(),"readExact":recovery}),
                    &mut stats.compacted_results,
                ));
            } else if policy.retrievable_references && r.text.len() > 2048 {
                candidate = Some((
                    json!({"previouslyDelivered":r.id,"sha256":digest(),"readExact":recovery}),
                    &mut stats.references,
                ));
            }
        }
        if let Some((value, counter)) = candidate {
            let projected = value.to_string();
            if projected.len() < r.text.len() {
                stats.delivered_bytes -= r.text.len() - projected.len();
                r.text = projected;
                *counter += 1;
                continue;
            }
        }
        if policy.retrievable_references || policy.deltas || policy.relevant_skill_sections {
            bases.insert(r.source.clone(), (r.id.clone(), r.text.clone()));
        }
    }
    stats
}

mod cache;
pub use cache::StableCachePrefix;
mod native;
pub(crate) use native::{apply, measure};

#[cfg(test)]
mod tests;
