//! Keep the provider's tier, progress group, count and names together in Discord.
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::config::Result;

const INCOMPLETE: &str = "The clan development report was incomplete or inconsistent";
pub(super) const LIST_INSTRUCTIONS: &str = "\nFor an allowed full English list of players grouped by Guardsmen or Specialists tier and next-tier progress, you must use get_clan_development with discord_roster when offered. This produces the final reply. Put only required exclusions in discord_roster.exclude_names, including the server's counter account when specified. For individual questions, counts, analysis, custom formats or other languages, omit discord_roster to work with the data.";

pub(super) fn can_list(binding: &super::Binding) -> bool {
    let properties = &binding.spec["parameters"]["properties"];
    binding.read_only
        && binding.tool == "get_clan_development"
        && binding.policy.result_fields.is_empty()
        && properties.is_object()
        && properties.get("discord_roster").is_none()
}

// Only the model-facing schema gets this option. Ordinary lookups, including
// questions about a single player, still return the provider's data to the model.
pub(super) fn offer_list(spec: &mut Value) {
    spec["parameters"]["properties"]["discord_roster"] = json!({
        "type": "object",
        "description": "Return the final grouped English roster directly, including maximum-tier names and counts. Omit for an ordinary lookup.",
        "properties": {
            "exclude_names": {
                "type": "array", "items": {"type": "string"},
                "description": "Exact full player names to exclude, case-insensitive. Use [] if none."
            }
        },
        "required": ["exclude_names"],
        "additionalProperties": false
    });
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct List {
    exclude_names: Vec<String>,
}

pub(super) fn take_list(args: &mut Map<String, Value>) -> Result<Option<List>> {
    args.remove("discord_roster")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| "Invalid roster options")
}

#[derive(Deserialize)]
struct Report {
    coverage: Coverage,
    data: Roster,
}

#[derive(Deserialize)]
struct Coverage {
    truncated: bool,
    roster_stale: bool,
    roster_observed_at: Option<String>,
}

#[derive(Deserialize)]
struct Roster {
    category: String,
    cutoff: u8,
    total: usize,
    tiers: Vec<Tier>,
}

#[derive(Deserialize)]
struct Tier {
    tier: Option<u8>,
    total: usize,
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    status: String,
    count: usize,
    players: Vec<Player>,
}

#[derive(Deserialize)]
struct Player {
    name: Option<String>,
    level: Option<u8>,
}

impl Group {
    fn consistent(&self, cutoff: u8) -> bool {
        self.count == self.players.len()
            && self
                .players
                .iter()
                .all(|player| match self.status.as_str() {
                    "at_or_below" => player.level.is_some_and(|level| level <= cutoff),
                    "above" => player
                        .level
                        .is_some_and(|level| level > cutoff && level <= 10),
                    _ => player.level.is_none(),
                })
    }
}

impl List {
    pub(super) fn render(self, result: &str) -> Result<String> {
        let Report { coverage, data } = serde_json::from_str(result).map_err(|_| INCOMPLETE)?;
        let (category, prefix) = match data.category.as_str() {
            "guardsmen" => ("Guardsmen", "G"),
            "specialists" => ("Specialists", "S"),
            _ => return Err(INCOMPLETE),
        };
        let cutoff = data.cutoff;
        if coverage.truncated || cutoff > 10 {
            return Err(INCOMPLETE);
        }
        let excluded: Vec<_> = self
            .exclude_names
            .iter()
            .map(|s| s.to_lowercase())
            .collect();
        let mut lines = Vec::new();
        let mut total = 0;
        let mut listed = 0;
        for tier in data.tiers {
            let mut tier_count = 0;
            for group in tier.groups {
                if !group.consistent(cutoff) {
                    return Err(INCOMPLETE);
                }
                tier_count += group.count;
                let label = match (tier.tier, group.status.as_str()) {
                    (Some(9), "maximum_tier") => format!("{prefix}9 · Maximum"),
                    (None, "unknown_tier") => "Unknown tier".into(),
                    (Some(t @ 1..=8), status) => match status {
                        "at_or_below" => format!("{prefix}{t} · {cutoff}/10 or below"),
                        "above" => format!("{prefix}{t} · Above {cutoff}/10"),
                        "tier_mismatch" => format!(
                            "{prefix}{t} · Progress to {prefix}{} unknown because research is for a different tier",
                            t + 1
                        ),
                        "missing" => format!("{prefix}{t} · No current progress reading"),
                        "other_scale" => format!("{prefix}{t} · Research uses a different scale"),
                        _ => return Err(INCOMPLETE),
                    },
                    _ => return Err(INCOMPLETE),
                };
                let names: Vec<_> = group
                    .players
                    .into_iter()
                    .map(|player| player.name.unwrap_or_default())
                    .filter(|name| !excluded.contains(&name.to_lowercase()))
                    .map(|name| display_name(&name))
                    .collect();
                if !names.is_empty() {
                    listed += names.len();
                    lines.push(format!(
                        "**{label} ({})** — {}",
                        names.len(),
                        names.join(", ")
                    ));
                }
            }
            if tier_count != tier.total {
                return Err(INCOMPLETE);
            }
            total += tier_count;
        }
        if total != data.total {
            return Err(INCOMPLETE);
        }
        let noun = if listed == 1 { "player" } else { "players" };
        let mut text = format!("**{category} · {listed} {noun}**");
        if listed < total {
            text.push_str(&format!(" · {} excluded", total - listed));
        }
        if let Some(at) = coverage.roster_observed_at {
            let at = DateTime::parse_from_rfc3339(&at)
                .map_err(|_| INCOMPLETE)?
                .with_timezone(&Utc);
            text.push_str(&format!(
                "\nRoster observed {}",
                at.format("%d %b %Y at %H:%M UTC")
            ));
        }
        if coverage.roster_stale {
            text.push_str(" · Roster may be out of date");
        }
        for line in lines {
            text.push_str("\n\n");
            text.push_str(&line);
        }
        if text.len() > 16 * 1024 {
            return Err("The grouped roster is too long for Discord");
        }
        Ok(text)
    }
}

// Only display names are copied from the provider. Keep them on one line and
// prevent mentions, email addresses and Markdown from becoming roster markup.
fn display_name(name: &str) -> String {
    if name.trim().is_empty() {
        return "Unnamed player".into();
    }
    if name.contains(['@', '＠']) || name.contains("://") {
        return "[redacted]".into();
    }
    let mut escaped = String::new();
    for ch in name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
    {
        if "\\`*_~|<>[]".contains(ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> Value {
        json!({
            "coverage":{"truncated":false,"roster_stale":false},
            "data":{"category":"guardsmen","cutoff":8,"total":3,"tiers":[
                {"tier":8,"total":3,"groups":[
                    {"status":"tier_mismatch","count":1,"players":[{"name":"Sam","level":null}]},
                    {"status":"missing","count":2,"players":[{"name":"Lee","level":null},{"name":"Lee","level":null}]}
                ]}
            ]}
        })
    }

    fn render(report: Value) -> Result<String> {
        List {
            exclude_names: vec![],
        }
        .render(&report.to_string())
    }

    #[test]
    fn mismatches_stay_with_the_resolved_tier_and_duplicate_names_are_counted() {
        let text = render(report()).unwrap();
        let mismatch = text.lines().find(|line| line.contains("Sam")).unwrap();
        assert!(mismatch.contains("G8") && mismatch.contains("Progress to G9 unknown"));
        assert!(mismatch.contains("different tier"));
        let missing = text.lines().find(|line| line.contains("Lee")).unwrap();
        assert!(missing.contains("No current progress") && missing.contains("(2)"));
        assert_eq!(missing.matches("Lee").count(), 2);
        assert!(!text.contains("/10"));
    }

    #[test]
    fn reject_partial_or_inconsistent_groups_before_listing_any_names() {
        for (path, value) in [
            ("/coverage/truncated", json!(true)),
            ("/data/total", json!(4)),
            ("/data/tiers/0/total", json!(2)),
            ("/data/tiers/0/groups/0/players", json!([])),
            ("/data/tiers/0/groups/0/status", json!("maximum_tier")),
            ("/data/tiers/0/groups/0/status", json!("at_or_below")),
        ] {
            let mut data = report();
            *data.pointer_mut(path).unwrap() = value;
            assert_eq!(render(data), Err(INCOMPLETE), "{path}");
        }
    }
}
