//! Numeric family identities for the eight stable latest selectors. Provider inventory order,
//! lexical ordering and snapshot dates never determine a family version.

/// The company whose model naming a family follows. It decides the upstream grammar and the
/// provider namespace a model id may carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Publisher {
    OpenAi,
    Anthropic,
}

impl Publisher {
    /// The namespace an upstream id may be prefixed with (`openai/gpt-6-sol`).
    pub fn namespace(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }
}

/// Each family with its publisher, so no publisher is inferred from a position in this list.
pub const FAMILIES: [(&str, Publisher); 8] = [
    ("astra", Publisher::OpenAi),
    ("sol", Publisher::OpenAi),
    ("terra", Publisher::OpenAi),
    ("luna", Publisher::OpenAi),
    ("fable", Publisher::Anthropic),
    ("opus", Publisher::Anthropic),
    ("sonnet", Publisher::Anthropic),
    ("haiku", Publisher::Anthropic),
];

/// The stable name and publisher of `family`, if it is one of the eight.
pub fn family(name: &str) -> Option<(&'static str, Publisher)> {
    FAMILIES.iter().copied().find(|(f, _)| *f == name)
}

/// The names of the eight families, in their configured order.
pub fn family_names() -> impl Iterator<Item = &'static str> {
    FAMILIES.iter().map(|(name, _)| *name)
}

fn publishes(family: &str, publisher: Publisher) -> bool {
    self::family(family).is_some_and(|(_, p)| p == publisher)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedVersion {
    pub family: &'static str,
    pub version: Vec<u32>,
    /// Provider namespace, retained to avoid equating e.g. two OpenRouter publishers.
    pub namespace: String,
    /// A dated snapshot identifies a concrete upstream, but is not a family version.
    pub snapshot: Option<String>,
}

pub fn alias_id(family: &str) -> String {
    format!("{family}-latest")
}

pub fn alias_family(id: &str) -> Option<&'static str> {
    let name = id.strip_suffix("-latest")?;
    family(name).map(|(name, _)| name)
}

/// Accept only the model family's full upstream grammar. In particular `latest`, preview
/// suffixes, extra family names and date-only versions cannot masquerade as numeric releases.
pub fn parse(upstream: &str) -> Option<ParsedVersion> {
    let lower = upstream.to_ascii_lowercase();
    let (namespace, model) = lower.rsplit_once('/').unwrap_or(("", lower.as_str()));
    if model.is_empty() || namespace.split('/').any(|p| p.is_empty()) && !namespace.is_empty() {
        return None;
    }
    let (model, snapshot) = model
        .rsplit_once('-')
        .map_or((model, None), |(head, tail)| {
            if tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_digit()) {
                (head, Some(tail.to_owned()))
            } else {
                (model, None)
            }
        });
    let (family, digits, separators): (&str, &str, &[char]) =
        if let Some(rest) = model.strip_prefix("gpt-") {
            let (digits, family) = rest.rsplit_once('-')?;
            if !publishes(family, Publisher::OpenAi) {
                return None;
            }
            (family, digits, &['.'])
        } else {
            let rest = model.strip_prefix("claude-")?;
            let (first, after) = rest.split_once('-')?;
            let (family, digits) = if publishes(first, Publisher::Anthropic) {
                (first, after)
            } else {
                // Anthropic's older releases place the numeric version before the family.
                let (digits, family) = rest.rsplit_once('-')?;
                (family, digits)
            };
            if !publishes(family, Publisher::Anthropic) {
                return None;
            }
            (family, digits, &['.', '-'])
        };
    let publisher = self::family(family)?.1.namespace();
    if !namespace.is_empty() && namespace != publisher {
        return None;
    }
    let mut version = Vec::new();
    for part in digits.split(separators) {
        // Eight digits are a snapshot date, never a version component; leading zeroes and
        // zero versions are rejected rather than normalizing malformed provider identities.
        if part.is_empty()
            || part.len() >= 8
            || !part.bytes().all(|b| b.is_ascii_digit())
            || part.len() > 1 && part.starts_with('0')
        {
            return None;
        }
        version.push(part.parse::<u32>().ok()?);
    }
    if version.first().copied()? == 0 {
        return None;
    }
    while version.len() > 1 && version.last() == Some(&0) {
        version.pop();
    }
    Some(ParsedVersion {
        family: self::family(family)?.0,
        version,
        namespace: namespace.to_owned(),
        snapshot,
    })
}

/// One concrete version in an exact connection scope.
#[derive(Clone, Debug)]
pub struct ScopedTarget {
    pub model_id: crate::protocol::Id,
    pub connection_id: crate::protocol::Id,
}

/// Current targets of a family, independently in each configured connection/provider scope.
/// Inventory and policy establish identity first; credentials, cooldowns and request capability
/// constraints are assessed afterwards and cannot relabel an older release as latest.
pub fn scoped_targets(
    family: &str,
    models: &std::collections::BTreeMap<String, crate::ports::storage::StoredRouteModel>,
    connections: &[crate::ports::router::ConnectionStatus],
) -> Vec<ScopedTarget> {
    scoped_versions(family, models, connections)
        .into_iter()
        .filter_map(|versions| versions.into_iter().next())
        .collect()
}

/// Listed versions in each permitted connection scope, newest first. Different
/// snapshots are distinct candidates. Duplicate rows for the same upstream use
/// the canonical row, including when it is disabled.
pub(super) fn scoped_versions(
    family: &str,
    models: &std::collections::BTreeMap<String, crate::ports::storage::StoredRouteModel>,
    connections: &[crate::ports::router::ConnectionStatus],
) -> Vec<Vec<ScopedTarget>> {
    use std::cmp::Reverse;
    use std::collections::BTreeMap;
    struct Candidate<'a> {
        model: &'a crate::ports::storage::StoredRouteModel,
        connection_id: &'a crate::protocol::Id,
        version: Vec<u32>,
        undated: bool,
    }
    impl Candidate<'_> {
        fn rank(&self) -> (&[u32], bool, bool, Reverse<&str>) {
            (
                &self.version,
                self.undated,
                self.model.connection_id.is_some(),
                Reverse(self.model.id.as_str()),
            )
        }
    }

    let mut scopes: BTreeMap<_, BTreeMap<&str, Candidate<'_>>> = BTreeMap::new();
    for model in models.values() {
        if super::is_retired_claude_subscription(&model.endpoint_profile) {
            continue;
        }
        let Some(parsed) = parse(&model.upstream_model_id).filter(|p| p.family == family) else {
            continue;
        };
        for connection in connections
            .iter()
            .filter(|c| c.profile == model.endpoint_profile)
            .filter(|c| model.connection_id.as_ref().is_none_or(|id| id == &c.id))
            .filter(|c| c.permits(&model.upstream_model_id))
            .filter(|c| {
                c.discovered.as_ref().is_some_and(|d| {
                    super::select::lists(&model.endpoint_profile, d, &model.upstream_model_id)
                })
            })
        {
            let versions = scopes
                .entry((connection.profile.as_str(), connection.id.as_str()))
                .or_default();
            let upstream = model.upstream_model_id.as_str();
            let candidate = Candidate {
                model,
                connection_id: &connection.id,
                version: parsed.version.clone(),
                undated: parsed.snapshot.is_none(),
            };
            if versions
                .get(upstream)
                .is_none_or(|previous| candidate.rank() > previous.rank())
            {
                versions.insert(upstream, candidate);
            }
        }
    }
    scopes
        .into_values()
        .map(|versions| {
            let mut ranked: Vec<_> = versions.into_values().collect();
            // Equal versions prefer an undated identity, then a bound row, then a stable ID.
            ranked.sort_unstable_by(|left, right| right.rank().cmp(&left.rank()));
            ranked
                .into_iter()
                .map(|candidate| ScopedTarget {
                    model_id: candidate.model.id.clone(),
                    connection_id: candidate.connection_id.clone(),
                })
                .collect()
        })
        .collect()
}

/// Deduplicated catalog projection of current targets. Routing must use `scoped_targets` so a
/// global row cannot escape the connection where it actually is the numeric maximum.
pub fn targets(
    family: &str,
    models: &std::collections::BTreeMap<String, crate::ports::storage::StoredRouteModel>,
    connections: &[crate::ports::router::ConnectionStatus],
) -> Vec<crate::protocol::Id> {
    let mut seen = std::collections::BTreeSet::new();
    scoped_targets(family, models, connections)
        .into_iter()
        .filter_map(|target| {
            seen.insert(target.model_id.as_str().to_owned())
                .then_some(target.model_id)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_versions_do_not_compare_lexically_or_by_snapshot() {
        assert!(parse("gpt-6.10-sol").unwrap().version > parse("gpt-6.9-sol").unwrap().version);
        assert!(
            parse("claude-opus-6-10").unwrap().version > parse("claude-opus-6-9").unwrap().version
        );
        let dated = parse("anthropic/claude-sonnet-5-5-20261105").unwrap();
        assert_eq!(dated.version, vec![5, 5]);
        assert_eq!(dated.snapshot.as_deref(), Some("20261105"));
        assert_eq!(dated.namespace, "anthropic");
        assert_eq!(parse("claude-sonnet-5.5").unwrap().version, dated.version);
        assert_eq!(
            parse("claude-3-7-sonnet-20250219").unwrap().version,
            vec![3, 7]
        );
        assert_eq!(parse("claude-5.5-opus").unwrap().family, "opus");
        assert_eq!(parse("openai/gpt-6.10-sol").unwrap().family, "sol");
        assert_eq!(parse("gpt-6.0-sol").unwrap().version, vec![6]);
    }

    #[test]
    fn families_have_exact_boundaries_and_numeric_versions() {
        for (family, publisher) in FAMILIES {
            assert_eq!(alias_family(&alias_id(family)), Some(family));
            let upstream = if publisher == Publisher::OpenAi {
                format!("gpt-7.2-{family}")
            } else {
                format!("claude-{family}-7-2")
            };
            assert_eq!(parse(&upstream).unwrap().family, family);
        }
        for invalid in [
            "gpt-6-sol-preview",
            "gpt-latest-sol",
            "gpt-6-solar",
            "gpt-6..1-sol",
            "claude-sonnet-latest",
            "claude-sonnet-20261105",
            "claude-sonnet-5-20261105-extra",
            "claude-sonnet-5-01",
            "gpt-0-sol",
            "claude-sonnet-5-",
            "gpt-6-sol/",
            "gpt-6-solitude",
            "otherpublisher/gpt-99-sol",
            "otherpublisher/claude-opus-99",
            "openai/claude-opus-99",
            "anthropic/gpt-99-sol",
            "nested/openai/gpt-99-sol",
        ] {
            assert!(parse(invalid).is_none(), "{invalid}");
        }
    }
}
