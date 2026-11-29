//! The identities of the callers of the service and the priorities of their runs,
//! `simrun.service.auth`.
//!
//! The tokens are a YAML mapping of a token to an identity, `{<token>: {name: mk,
//! kind: person}}`; a person is their own owner, an agent names the person it
//! acts for. A token is compared in constant time.

use std::path::Path;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use simrun_core::pyfmt::repr_str;
use simrun_core::value::Value;
use simrun_core::workflow::Priority;

/// Who calls the service: a person or an agent acting for a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// Name of the person or the agent.
    pub name: String,
    /// `person` or `agent`.
    pub kind: IdentityKind,
    /// The person responsible; a person's owner is the person.
    pub owner: String,
}

/// The kind of an identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IdentityKind {
    /// A person.
    Person,
    /// An agent acting for a person.
    Agent,
}

/// A tokens file which cannot be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TokensError(pub String);

/// The identity of the mapping of a token, as the python model validates it.
fn identity_of(value: &Value) -> Result<Identity, String> {
    let Some(map) = value.as_map() else {
        return Err("Input should be a valid dictionary or instance of Identity".to_owned());
    };
    let text = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_owned);
    let name = text("name").ok_or("name: Field required")?;
    let kind = match text("kind").as_deref() {
        Some("person") => IdentityKind::Person,
        Some("agent") => IdentityKind::Agent,
        _ => return Err("kind: Input should be 'person' or 'agent'".to_owned()),
    };
    let owner = match (kind, map.get("owner")) {
        (IdentityKind::Person, None | Some(Value::Null)) => name.clone(),
        (IdentityKind::Person, Some(owner)) => {
            if owner.as_str() != Some(name.as_str()) {
                return Err(format!(
                    "Value error, the owner of the person {} is the person, not {}",
                    repr_str(&name),
                    simrun_core::pyfmt::repr(owner)
                ));
            }
            name.clone()
        }
        (IdentityKind::Agent, owner) => match owner.and_then(Value::as_str) {
            Some(owner) if !owner.is_empty() => owner.to_owned(),
            _ => {
                return Err(format!(
                    "Value error, the agent {} has no owner",
                    repr_str(&name)
                ));
            }
        },
    };
    Ok(Identity { name, kind, owner })
}

/// The identities by token of a YAML text, `load_tokens` of the service.
///
/// # Errors
///
/// The text is no mapping of a non-empty token to an identity.
pub fn parse_tokens(text: &str, path: &Path) -> Result<IndexMap<String, Identity>, TokensError> {
    let at = |m: &str| TokensError(format!("{}: {m}", path.display()));
    let data = simrun_core::yaml::safe_load(text).map_err(|e| at(&e.to_string()))?;
    let mut tokens = IndexMap::new();
    let map = match &data {
        Value::Null => return Ok(tokens),
        Value::Map(map) if map.is_empty() => return Ok(tokens),
        Value::Map(map) => map,
        _ => return Err(at("not a mapping of token to identity")),
    };
    for (token, identity) in map.iter() {
        let Some(token) = token.as_str().filter(|t| !t.is_empty()) else {
            return Err(at("a token must be a non-empty string"));
        };
        let identity = identity_of(identity)
            .map_err(|e| at(&format!("1 validation error for Identity: {e}")))?;
        tokens.insert(token.to_owned(), identity);
    }
    Ok(tokens)
}

/// Read the tokens file, `load_tokens` of the service.
///
/// # Errors
///
/// The file cannot be read or is no mapping of token to identity.
pub fn load_tokens(path: &Path) -> Result<IndexMap<String, Identity>, TokensError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| TokensError(format!("{}: {e}", path.display())))?;
    parse_tokens(&text, path)
}

/// Whether two byte strings are equal, in a time which does not depend on where
/// they differ (`hmac.compare_digest`).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = u8::from(a.len() != b.len());
    for (i, x) in a.iter().enumerate() {
        diff |= x ^ b.get(i).copied().unwrap_or(!x);
    }
    diff == 0
}

/// The identity of a token, every token compared; None for an unknown token.
pub fn authenticate<'a>(
    tokens: &'a IndexMap<String, Identity>,
    token: &str,
) -> Option<&'a Identity> {
    let mut found = None;
    for (known, identity) in tokens {
        if constant_time_eq(known.as_bytes(), token.as_bytes()) {
            found = Some(identity);
        }
    }
    found
}

/// The priority of the runs of an identity: `owner` for the owner of the
/// service and the owner's agents, `standard` for other people, `agent` for
/// their agents.
pub fn priority_of(identity: &Identity, owner: &str) -> Priority {
    if identity.owner == owner {
        Priority::Owner
    } else if identity.kind == IdentityKind::Person {
        Priority::Standard
    } else {
        Priority::Agent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<IndexMap<String, Identity>, TokensError> {
        parse_tokens(text, Path::new("tokens.yaml"))
    }

    #[test]
    fn people_own_themselves_and_agents_name_their_owner() {
        let tokens = parse("t1: {name: mk, kind: person}\nt2: {name: bot, kind: agent, owner: mk}\nt3: {name: jo, kind: person}\n").unwrap();
        assert_eq!(tokens["t1"].owner, "mk");
        assert_eq!(tokens["t2"].owner, "mk");
        assert_eq!(priority_of(&tokens["t1"], "mk"), Priority::Owner);
        assert_eq!(priority_of(&tokens["t2"], "mk"), Priority::Owner);
        assert_eq!(priority_of(&tokens["t3"], "mk"), Priority::Standard);
        assert_eq!(authenticate(&tokens, "t3").unwrap().name, "jo");
        assert!(authenticate(&tokens, "t").is_none());
        assert!(authenticate(&tokens, "t11").is_none());
    }

    #[test]
    fn refusals() {
        assert!(parse("").unwrap().is_empty());
        assert!(parse("[1]").unwrap_err().0.contains("not a mapping"));
        assert!(
            parse("t: {name: a, kind: agent}")
                .unwrap_err()
                .0
                .contains("has no owner")
        );
        assert!(
            parse("t: {name: a, kind: person, owner: b}")
                .unwrap_err()
                .0
                .contains("is the person")
        );
        assert!(
            parse("'': {name: a, kind: person}")
                .unwrap_err()
                .0
                .contains("non-empty")
        );
    }
}
