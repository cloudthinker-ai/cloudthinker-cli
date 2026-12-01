use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub(crate) const MAX_PLAN_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct InvalidPlan;

#[derive(Default, Deserialize, Serialize)]
#[serde(untagged)]
enum Attribute {
    #[default]
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    List(Vec<Attribute>),
    Object(BTreeMap<String, Attribute>),
}

type Secrets = BTreeSet<String>;

impl Attribute {
    fn get(&self, name: &str) -> Option<&Self> {
        match self {
            Self::Object(values) => values.get(name),
            _ => None,
        }
    }

    fn index(&self, index: usize) -> Option<&Self> {
        match self {
            Self::List(values) => values.get(index),
            _ => None,
        }
    }

    fn hidden(mask: &Self) -> bool {
        match mask {
            Self::Bool(hidden) => *hidden,
            Self::List(values) => values.iter().any(Self::hidden),
            Self::Object(values) => values.values().any(Self::hidden),
            Self::Null => false,
            Self::Number(_) | Self::String(_) => true,
        }
    }

    fn collect_values(&self, secrets: &mut Secrets) {
        match self {
            Self::String(value) if !value.is_empty() => {
                secrets.insert(value.clone());
            }
            Self::List(values) => values
                .iter()
                .for_each(|value| value.collect_values(secrets)),
            Self::Object(values) => values
                .values()
                .for_each(|value| value.collect_values(secrets)),
            _ => {}
        }
    }

    fn collect_hidden(&self, mask: &Self, secrets: &mut Secrets) {
        if matches!(mask, Self::Bool(true) | Self::Number(_) | Self::String(_)) {
            self.collect_values(secrets);
            return;
        }
        match (self, mask) {
            (Self::Object(values), Self::Object(masks)) => {
                for (key, mask) in masks {
                    if let Some(value) = values.get(key) {
                        value.collect_hidden(mask, secrets);
                    }
                }
            }
            (Self::List(values), Self::List(masks)) => {
                for (value, mask) in values.iter().zip(masks) {
                    value.collect_hidden(mask, secrets);
                }
            }
            _ if Self::hidden(mask) => self.collect_values(secrets),
            _ => {}
        }
    }

    fn strip_copies(&mut self, secrets: &Secrets) {
        match self {
            Self::String(value) if secrets.contains(value) => *self = Self::Null,
            Self::List(values) => values
                .iter_mut()
                .for_each(|value| value.strip_copies(secrets)),
            Self::Object(values) => {
                values.retain(|key, _| !secrets.contains(key));
                values
                    .values_mut()
                    .for_each(|value| value.strip_copies(secrets));
            }
            _ => {}
        }
    }

    fn strip(&mut self, left: Option<&Self>, right: Option<&Self>) {
        let masks = [left, right];
        if masks
            .into_iter()
            .flatten()
            .any(|mask| matches!(mask, Self::Bool(true) | Self::Number(_) | Self::String(_)))
        {
            *self = Self::Null;
            return;
        }
        match self {
            Self::Object(values)
                if !masks
                    .into_iter()
                    .flatten()
                    .any(|mask| matches!(mask, Self::List(_))) =>
            {
                values.retain(|key, _| {
                    !key.ends_with("_sensitive")
                        && !masks
                            .into_iter()
                            .flatten()
                            .filter_map(|mask| mask.get(key))
                            .any(Self::hidden)
                });
                for value in values.values_mut() {
                    value.strip(None, None);
                }
            }
            Self::List(values)
                if !masks
                    .into_iter()
                    .flatten()
                    .any(|mask| matches!(mask, Self::Object(_))) =>
            {
                for (index, value) in values.iter_mut().enumerate() {
                    value.strip(
                        left.and_then(|mask| mask.index(index)),
                        right.and_then(|mask| mask.index(index)),
                    );
                }
            }
            _ if masks.into_iter().flatten().any(Self::hidden) => *self = Self::Null,
            _ => {}
        }
    }
}

#[derive(Deserialize)]
struct RawVariable {
    value: Attribute,
}

#[derive(Default, Deserialize)]
struct RawConfig {
    #[serde(default)]
    root_module: RawRoot,
}

#[derive(Default, Deserialize)]
struct RawRoot {
    #[serde(default)]
    variables: BTreeMap<String, VariableDefinition>,
}

#[derive(Deserialize)]
struct VariableDefinition {
    #[serde(default)]
    sensitive: bool,
}

#[derive(Default, Deserialize)]
struct RawState {
    #[serde(default)]
    values: RawValues,
}

#[derive(Default, Deserialize)]
struct RawValues {
    #[serde(default)]
    root_module: RawModule,
    #[serde(default)]
    outputs: BTreeMap<String, RawOutput>,
}

#[derive(Default, Deserialize)]
struct RawModule {
    #[serde(default)]
    resources: Vec<RawResourceValues>,
    #[serde(default)]
    child_modules: Vec<RawModule>,
}

#[derive(Deserialize)]
struct RawResourceValues {
    #[serde(default)]
    values: Attribute,
    #[serde(default)]
    sensitive_values: Attribute,
}

#[derive(Deserialize)]
struct RawOutput {
    #[serde(default)]
    value: Attribute,
    #[serde(default)]
    sensitive: bool,
}

impl RawModule {
    fn collect_secrets(&self, secrets: &mut Secrets) {
        for resource in &self.resources {
            resource
                .values
                .collect_hidden(&resource.sensitive_values, secrets);
        }
        for child in &self.child_modules {
            child.collect_secrets(secrets);
        }
    }
}

impl RawValues {
    fn collect_secrets(&self, secrets: &mut Secrets) {
        self.root_module.collect_secrets(secrets);
        for output in self.outputs.values().filter(|output| output.sensitive) {
            output.value.collect_values(secrets);
        }
    }
}

#[derive(Deserialize)]
struct RawPlan {
    format_version: String,
    timestamp: Option<DateTime<Utc>>,
    #[serde(default)]
    errored: bool,
    #[serde(default)]
    variables: BTreeMap<String, RawVariable>,
    #[serde(default)]
    configuration: RawConfig,
    #[serde(default)]
    planned_values: RawValues,
    #[serde(default)]
    prior_state: RawState,
    #[serde(default)]
    output_changes: BTreeMap<String, RawChange>,
    #[serde(default = "complete")]
    complete: bool,
    #[serde(default)]
    resource_drift: Vec<RawResource>,
    #[serde(default)]
    resource_changes: Vec<RawResource>,
    #[serde(default)]
    deferred_changes: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    action_invocations: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    deferred_action_invocations: Vec<serde::de::IgnoredAny>,
}

fn complete() -> bool {
    true
}

#[derive(Deserialize)]
struct RawResource {
    address: String,
    #[serde(rename = "type")]
    resource_type: String,
    mode: String,
    previous_address: Option<String>,
    change: RawChange,
}

#[derive(Deserialize)]
struct RawChange {
    actions: Vec<String>,
    #[serde(default)]
    before: Attribute,
    #[serde(default)]
    after: Attribute,
    #[serde(default)]
    before_sensitive: Attribute,
    #[serde(default)]
    after_sensitive: Attribute,
}

#[derive(Serialize)]
pub(super) struct ResourceArn {
    address: String,
    arn: String,
}

#[derive(Serialize)]
struct Change {
    actions: Vec<String>,
    before: Attribute,
    after: Attribute,
}

#[derive(Serialize)]
struct ResourceChange {
    address: String,
    #[serde(rename = "type")]
    resource_type: String,
    mode: String,
    moves_state: bool,
    change: Change,
}

#[derive(Serialize)]
pub(crate) struct StackPlan {
    addresses: BTreeSet<String>,
    resource_arns: Vec<ResourceArn>,
    resource_drift: Vec<ResourceChange>,
    resource_changes: Vec<ResourceChange>,
    complete: bool,
}

fn resource(raw: RawResource, secrets: &Secrets) -> ResourceChange {
    let RawChange {
        actions,
        mut before,
        mut after,
        before_sensitive,
        after_sensitive,
    } = raw.change;
    before.strip(Some(&before_sensitive), Some(&after_sensitive));
    after.strip(Some(&before_sensitive), Some(&after_sensitive));
    before.strip_copies(secrets);
    after.strip_copies(secrets);
    ResourceChange {
        address: raw.address,
        resource_type: raw.resource_type,
        mode: raw.mode,
        moves_state: raw.previous_address.is_some(),
        change: Change {
            actions,
            before,
            after,
        },
    }
}

fn is_aws_arn(value: &str) -> bool {
    let mut parts = value.splitn(6, ':');
    parts.next() == Some("arn")
        && parts
            .next()
            .is_some_and(|partition| partition == "aws" || partition.starts_with("aws-"))
        && parts.next().is_some_and(|service| !service.is_empty())
        && parts.next().is_some()
        && parts.next().is_some_and(|account| {
            account.is_empty()
                || (account.len() == 12 && account.bytes().all(|c| c.is_ascii_digit()))
        })
        && parts
            .next()
            .is_some_and(|resource| !resource.is_empty() && !value.chars().any(char::is_whitespace))
}

struct Stripped {
    timestamp: Option<DateTime<Utc>>,
    plan: StackPlan,
}

#[derive(Serialize)]
pub(crate) struct PlanArtifact {
    observed_at: DateTime<Utc>,
    plan: StackPlan,
}

#[cfg(any(unix, test))]
pub(crate) fn strip(bytes: &[u8]) -> Result<StackPlan, InvalidPlan> {
    strip_with_timestamp(bytes).map(|stripped| stripped.plan)
}

pub(crate) fn artifact(bytes: &[u8]) -> Result<PlanArtifact, InvalidPlan> {
    let stripped = strip_with_timestamp(bytes)?;
    Ok(PlanArtifact {
        observed_at: stripped.timestamp.ok_or(InvalidPlan)?,
        plan: stripped.plan,
    })
}

fn strip_with_timestamp(bytes: &[u8]) -> Result<Stripped, InvalidPlan> {
    let raw: RawPlan = serde_json::from_slice(bytes).map_err(|_| InvalidPlan)?;
    if raw.format_version.split('.').next() != Some("1") || raw.errored {
        return Err(InvalidPlan);
    }
    let mut secrets = Secrets::default();
    for (name, definition) in &raw.configuration.root_module.variables {
        if definition.sensitive
            && let Some(variable) = raw.variables.get(name)
        {
            variable.value.collect_values(&mut secrets);
        }
    }
    raw.planned_values.collect_secrets(&mut secrets);
    raw.prior_state.values.collect_secrets(&mut secrets);
    let changes = raw
        .resource_changes
        .iter()
        .chain(&raw.resource_drift)
        .map(|resource| &resource.change);
    for change in changes.chain(raw.output_changes.values()) {
        change
            .before
            .collect_hidden(&change.before_sensitive, &mut secrets);
        change
            .after
            .collect_hidden(&change.after_sensitive, &mut secrets);
    }
    if raw
        .resource_changes
        .iter()
        .chain(&raw.resource_drift)
        .any(|resource| {
            secrets.contains(&resource.address) || secrets.contains(&resource.resource_type)
        })
    {
        return Err(InvalidPlan);
    }
    let mut addresses = BTreeSet::new();
    let mut arns = BTreeSet::new();
    let mut changes = Vec::new();
    for change in raw
        .resource_changes
        .into_iter()
        .filter(|resource| resource.mode == "managed")
        .map(|item| resource(item, &secrets))
    {
        addresses.insert(change.address.clone());
        for key in ["arn", "id"] {
            if let Some(Attribute::String(arn)) = change.change.before.get(key)
                && is_aws_arn(arn)
            {
                arns.insert((change.address.clone(), arn.clone()));
            }
        }
        if change.change.actions.as_slice() != ["no-op"] || change.moves_state {
            changes.push(change);
        }
    }
    let resource_drift = raw
        .resource_drift
        .into_iter()
        .filter(|raw| raw.mode == "managed")
        .map(|item| resource(item, &secrets))
        .inspect(|item| {
            addresses.insert(item.address.clone());
        })
        .collect();
    let plan = StackPlan {
        addresses,
        resource_arns: arns
            .into_iter()
            .map(|(address, arn)| ResourceArn { address, arn })
            .collect(),
        resource_drift,
        resource_changes: changes,
        complete: raw.complete
            && raw.deferred_changes.is_empty()
            && raw.action_invocations.is_empty()
            && raw.deferred_action_invocations.is_empty(),
    };
    Ok(Stripped {
        timestamp: raw.timestamp,
        plan,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_preserves_public_numbers_and_booleans() -> Result<(), Box<dyn std::error::Error>> {
        let mut attributes: Attribute = serde_json::from_str(
            r#"{"enabled":false,"port":443,"private_flag":false,"private_port":443}"#,
        )?;
        let mask: Attribute = serde_json::from_str(r#"{"private_flag":true,"private_port":true}"#)?;
        let mut secrets = Secrets::new();
        attributes.collect_hidden(&mask, &mut secrets);
        attributes.strip(Some(&mask), None);
        attributes.strip_copies(&secrets);
        assert_eq!(
            serde_json::to_string(&attributes)?,
            r#"{"enabled":false,"port":443}"#
        );
        Ok(())
    }

    #[test]
    fn drift_artifact_removes_every_marked_copy_and_keeps_unmarked_drift()
    -> Result<(), Box<dyn std::error::Error>> {
        let raw = include_bytes!("../tests/fixtures/infra-ssm-drift-plan.json");
        let envelope = artifact(raw).map_err(|_| "fixture plan was refused")?;
        let normal = strip(raw).map_err(|_| "fixture worker plan was refused")?;
        let protected = serde_json::to_string(&envelope)?;
        assert_eq!(
            serde_json::to_vec(&envelope.plan)?,
            serde_json::to_vec(&normal)?
        );
        assert!(protected.contains("2026-11-30T04:08:58Z"));
        assert!(!protected.contains("fixture-sensitive-value-only"));
        assert!(protected.contains("unmarked-console-drift"));
        assert!(protected.contains("aws_s3_bucket.fixture"));
        assert!(protected.contains("arn:aws:s3:::ct-infra-lab-runner-fixture"));
        for field in [
            r#""prior_state":"#,
            r#""variables":"#,
            r#""configuration":"#,
            r#"_sensitive":"#,
        ] {
            assert!(!protected.contains(field));
        }
        Ok(())
    }
}
