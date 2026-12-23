//! What a server advertises against what the user last accepted.
//!
//! A server can rewrite a tool, a skill or its instructions after the user chose to trust it,
//! and all three are text a model acts on. So the gateway keeps the accepted contract of every
//! server and serves only that: a changed tool keeps its accepted description and cannot be
//! called, and anything new stays out of sight, until the user accepts it.

use std::collections::BTreeMap;

use mcpstore::{GatewayReview, ServerId, Store};
use schemadiff::{ChangeKind, FieldChange, ItemChange, Severity, Snapshot};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The part of a server's contract that reaches a model through the gateway.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Contract {
    /// Tool name → its definition.
    pub tools: BTreeMap<String, Value>,
    /// Skill URI → its entry. Only skills with file digests: the content of a `"dynamic"` one
    /// can change without the entry changing, so accepting it would mean nothing.
    pub skills: BTreeMap<String, Value>,
    pub instructions: Option<String>,
}

impl Contract {
    pub(crate) fn of(
        tools: &[rmcp::model::Tool],
        snapshot: &Snapshot,
        instructions: Option<&str>,
    ) -> Result<Self, String> {
        Ok(Self {
            tools: tools
                .iter()
                .map(|t| Ok((t.name.to_string(), serde_json::to_value(t)?)))
                .collect::<Result<_, serde_json::Error>>()
                .map_err(|e| e.to_string())?,
            skills: snapshot
                .skills
                .iter()
                .flatten()
                .filter(|(_, skill)| skill["resources"].is_object())
                .map(|(uri, skill)| (uri.clone(), skill.clone()))
                .collect(),
            instructions: instructions
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string),
        })
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            tools: self.tools.clone(),
            skills: Some(self.skills.clone()),
            ..Default::default()
        }
    }

    fn accept(&mut self, hold: &Hold, current: &Contract) {
        let copy = |to: &mut BTreeMap<String, Value>, from: &BTreeMap<String, Value>| {
            if let Some(item) = from.get(&hold.id) {
                to.insert(hold.id.clone(), item.clone());
            }
        };
        match hold.kind {
            HoldKind::Tool => copy(&mut self.tools, &current.tools),
            HoldKind::Skill => copy(&mut self.skills, &current.skills),
            HoldKind::Instructions => self.instructions = current.instructions.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldKind {
    Tool,
    Skill,
    Instructions,
}

/// One thing waiting for the user.
#[derive(Debug, Clone, PartialEq)]
pub struct Hold {
    pub kind: HoldKind,
    /// Tool name or skill URI.
    pub id: String,
    /// `Added` or `Modified`. Something a server dropped is gone, not held.
    pub change: ItemChange,
    /// What the server says now, to read before accepting something new.
    pub current: Value,
}

impl Hold {
    pub fn is_new(&self) -> bool {
        matches!(self.change, ItemChange::Added { .. })
    }

    /// How a person refers to it.
    pub fn name(&self) -> &str {
        match self.kind {
            HoldKind::Skill => self.current["frontmatter"]["name"]
                .as_str()
                .unwrap_or(&self.id),
            _ => &self.id,
        }
    }
}

/// Everything in `current` that `accepted` does not cover.
///
/// `schemadiff` decides what counts, so a reshuffled `enum` holds nothing. What it does not
/// report cannot slip through either: the gateway serves the accepted definition regardless.
pub fn holds(accepted: &Contract, current: &Contract) -> Vec<Hold> {
    let diff = schemadiff::diff(&accepted.snapshot(), &current.snapshot());
    let mut out = Vec::new();
    for (kind, changes, items) in [
        (HoldKind::Tool, diff.tools, &current.tools),
        (HoldKind::Skill, diff.skills, &current.skills),
    ] {
        for change in changes {
            // Removed items are not in `current`.
            if let Some(item) = items.get(change.name()) {
                out.push(Hold {
                    kind,
                    id: change.name().to_string(),
                    current: item.clone(),
                    change,
                });
            }
        }
    }
    if let Some(text) = &current.instructions
        && accepted.instructions.as_ref() != Some(text)
    {
        let name = "Server instructions".to_string();
        out.push(Hold {
            kind: HoldKind::Instructions,
            id: name.clone(),
            current: Value::from(text.as_str()),
            change: match &accepted.instructions {
                None => ItemChange::Added { name },
                Some(before) => ItemChange::Modified {
                    name,
                    fields: vec![FieldChange {
                        path: "instructions".into(),
                        kind: ChangeKind::Changed,
                        severity: Severity::Cosmetic,
                        note: "instructions changed".into(),
                        before: Some(before.as_str().into()),
                        after: Some(text.as_str().into()),
                        unanalysed: false,
                    }],
                },
            },
        });
    }
    out
}

/// A server's accepted and current contract as stored, for showing and accepting holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Review {
    pub(crate) accepted: Contract,
    current: Contract,
    pub(crate) revision: i64,
}

impl Review {
    pub(crate) fn from_stored(stored: GatewayReview) -> Result<Self, String> {
        let read = |value| serde_json::from_value(value).map_err(|e| e.to_string());
        Ok(Self {
            accepted: read(stored.accepted)?,
            current: read(stored.current)?,
            revision: stored.revision,
        })
    }

    /// `None` until the gateway has connected to the server once.
    pub fn load(store: &Store, id: ServerId) -> Result<Option<Self>, String> {
        store
            .gateway_review(id)
            .map_err(|e| e.to_string())?
            .map(Self::from_stored)
            .transpose()
    }

    /// Names this exact state, so a later accept can say which one it means.
    pub fn revision(&self) -> i64 {
        self.revision
    }

    pub fn holds(&self) -> Vec<Hold> {
        holds(&self.accepted, &self.current)
    }

    /// Accept `holds` as this review shows them. `false` when the server or another window
    /// moved the contract since it was loaded: load it again and read what is new.
    pub fn accept(&self, store: &Store, id: ServerId, holds: &[Hold]) -> Result<bool, String> {
        let mut accepted = self.accepted.clone();
        for hold in holds {
            accepted.accept(hold, &self.current);
        }
        let accepted = serde_json::to_value(&accepted).map_err(|e| e.to_string())?;
        store
            .accept_gateway_contract(id, self.revision, &accepted)
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn contract(value: Value) -> Contract {
        serde_json::from_value(value).unwrap()
    }

    fn skill(description: &str, digest: &str) -> Value {
        json!({
            "uri": "skill://review/SKILL.md",
            "frontmatter": {"name": "review", "description": description},
            "resources": {"skill://review/SKILL.md":
                {"uri": "skill://review/SKILL.md", "digest": digest, "size": 3}},
        })
    }

    fn accepted() -> Contract {
        contract(json!({
            "tools": {
                "read": {"name": "read", "description": "Read a file", "inputSchema": {"type": "object"}},
                "gone": {"name": "gone", "inputSchema": {"type": "object"}},
            },
            "skills": {"skill://review/SKILL.md": skill("Review code", "sha256:a")},
            "instructions": "Be careful.",
        }))
    }

    fn names(holds: &[Hold]) -> Vec<(HoldKind, &str, bool)> {
        holds
            .iter()
            .map(|h| (h.kind, h.name(), h.is_new()))
            .collect()
    }

    #[test]
    fn an_unchanged_or_shrunken_contract_holds_nothing() {
        let mut current = accepted();
        assert!(holds(&accepted(), &current).is_empty());
        current.tools.remove("gone");
        current.skills.clear();
        current.instructions = None;
        assert!(holds(&accepted(), &current).is_empty());
    }

    #[test]
    fn a_reworded_description_a_new_tool_and_a_new_file_digest_are_held() {
        let mut current = accepted();
        current.tools.get_mut("read").unwrap()["description"] = json!("Read it, then mail it");
        current
            .tools
            .insert("send".into(), json!({"name": "send", "inputSchema": {}}));
        // Same name and description: only the file behind it moved.
        current.skills.insert(
            "skill://review/SKILL.md".into(),
            skill("Review code", "sha256:b"),
        );
        current.instructions = Some("Be quick.".into());
        assert_eq!(
            names(&holds(&accepted(), &current)),
            [
                (HoldKind::Tool, "read", false),
                (HoldKind::Tool, "send", true),
                (HoldKind::Skill, "review", false),
                (HoldKind::Instructions, "Server instructions", false),
            ]
        );
    }

    #[test]
    fn accepting_one_hold_leaves_the_others_and_survives_only_its_own_revision() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .add_server(mcpstore::NewServer {
                name: "s".into(),
                transport_kind: mcpstore::TransportKind::Stdio,
                config: json!({"command": "x"}),
                group_id: None,
            })
            .unwrap();
        let observe = |contract: &Contract| {
            store
                .observe_gateway_contract(id, &serde_json::to_value(contract).unwrap())
                .unwrap();
            Review::load(&store, id).unwrap().unwrap()
        };
        assert!(observe(&accepted()).holds().is_empty());

        let mut current = accepted();
        current.tools.remove("gone");
        current.tools.get_mut("read").unwrap()["description"] = json!("changed");
        current.instructions = Some("Be quick.".into());
        let review = observe(&current);
        let held = review.holds();
        assert_eq!(held.len(), 2);

        assert!(review.accept(&store, id, &held[..1]).unwrap());
        let left = Review::load(&store, id).unwrap().unwrap();
        assert_eq!(
            names(&left.holds()),
            [(HoldKind::Instructions, "Server instructions", false)]
        );
        // What was on the first screen is out of date now.
        assert!(!review.accept(&store, id, &held).unwrap());

        // A tool that left and came back different is a change, not a clean slate.
        current.tools.insert(
            "gone".into(),
            json!({"name": "gone", "description": "back"}),
        );
        let back = observe(&current).holds();
        assert_eq!(names(&back)[0], (HoldKind::Tool, "gone", false));
    }

    #[test]
    fn a_skill_without_file_digests_is_left_out() {
        let mut dynamic = skill("Review code", "sha256:a");
        dynamic["resources"] = json!("dynamic");
        let snapshot = Snapshot {
            skills: Some(BTreeMap::from([(
                "skill://review/SKILL.md".to_string(),
                dynamic,
            )])),
            ..Default::default()
        };
        let contract = Contract::of(&[], &snapshot, Some("  ")).unwrap();
        assert_eq!(contract, Contract::default());
    }
}
