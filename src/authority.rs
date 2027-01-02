//! Value types shared by verification and authorization. No store or network
//! handle belongs to a policy; the binding is installed once per connection.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) struct Binding {
    pub(crate) principal: String,
    pub(crate) revision: i64,
    pub(crate) policy: Policy,
}

impl Binding {
    pub(crate) fn allows(&self, principal: &str, grant: &str) -> bool {
        self.policy.members.get(principal).is_some_and(|member| {
            !member.leaves.is_empty() && member.grants.iter().any(|g| g == grant)
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub rule: Rule,
    pub members: BTreeMap<String, Member>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub leaves: Vec<String>,
    pub grants: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// All required, enumerated and pair inputs must exist and be nonempty.
    pub required: Vec<String>,
    #[serde(default)]
    pub absent: Vec<String>,
    /// Include every file whose path starts with a prefix (e.g. "config/").
    #[serde(default)]
    pub prefixes: Vec<String>,
    /// Both files are inputs. Reject simultaneous exact UTF-8 byte matches.
    pub forbid_pair: Option<[(String, String); 2]>,
    /// Policy and environment labels, not host environment variables.
    pub version: String,
    pub environment: String,
}
