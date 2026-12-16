//! The startup policy: values from the caller's configuration, given once when the daemon starts and kept for its
//! life. A request may carry a field of a policy field's name only to tighten it, by the rule the policy field
//! declares (`Narrow`); the kit merges the two before the harness sees the request, and refuses what would loosen.

use serde_json::{Map, Value};

use crate::spec::{Args, Narrow, Spec};

/// The refusal a request gets when its policy is not the daemon's.
pub const MISMATCH: &str = "the daemon runs with another policy; stop it first";

/// Reads a `--policy` value: a JSON object, or `@FILE` holding one.
pub fn read(text: &str) -> Result<Value, String> {
    let (text, from) = match text.strip_prefix('@') {
        Some(path) => (
            std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read the policy {path}: {e}"))?,
            format!(" in {path}"),
        ),
        None => (text.to_owned(), String::new()),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err(format!("the policy{from} is not a JSON object")),
        Err(e) => Err(format!("the policy{from} is not JSON: {e}")),
    }
}

/// Checks a policy object against the harness's policy spec.
pub fn check(spec: &Spec, value: &Value) -> Result<Args, String> {
    let Value::Object(fields) = value else {
        return Err("a policy is a JSON object".to_owned());
    };
    spec.check(fields.clone())
        .map_err(|why| format!("the policy: {why}"))
}

/// The request's input with each field the policy narrows merged into what applies: the policy's value where the
/// request has none, the request's where it only tightens the policy's. A loosening is refused.
pub fn narrow(
    policy_spec: &Spec,
    policy: &Args,
    command: &Spec,
    request: Args,
) -> Result<Args, String> {
    let mut input = request.0;
    for field in &policy_spec.fields {
        let Some(rule) = field.narrow else { continue };
        if command.find(field.name).is_none() {
            continue;
        }
        let name = field.name;
        let Some(base) = policy.0.get(name) else {
            continue;
        };
        let merged = match (rule, input.get(name)) {
            (_, None) => base.clone(),
            (Narrow::Within, Some(Value::Array(items))) => {
                let allowed = base.as_array().map(Vec::as_slice).unwrap_or_default();
                if let Some(outside) = items.iter().find(|i| !allowed.contains(i)) {
                    return Err(format!(
                        "{name} may only narrow the policy's; {outside} is not in it"
                    ));
                }
                Value::Array(items.clone())
            }
            (Narrow::Adds, Some(Value::Array(items))) => {
                let mut all = base.as_array().cloned().unwrap_or_default();
                for item in items {
                    if !all.contains(item) {
                        all.push(item.clone());
                    }
                }
                Value::Array(all)
            }
            (Narrow::AtMost, Some(Value::Number(n))) => match (n.as_u64(), base.as_u64()) {
                (Some(v), Some(most)) if v <= most => Value::from(v),
                (_, most) => {
                    return Err(format!(
                        "{name} may only narrow the policy's; it is at most {}",
                        most.unwrap_or_default()
                    ));
                }
            },
            (Narrow::AtLeast, Some(Value::Number(n))) => match (n.as_u64(), base.as_u64()) {
                (Some(v), Some(least)) if v >= least => Value::from(v),
                (_, least) => {
                    return Err(format!(
                        "{name} may only narrow the policy's; it is at least {}",
                        least.unwrap_or_default()
                    ));
                }
            },
            (_, Some(_)) => return Err(format!("{name} does not fit the policy's {name}")),
        };
        input.insert(name.to_owned(), merged);
    }
    Ok(Args(input))
}

/// The empty policy, for a daemon started without one.
pub fn none() -> Value {
    Value::Object(Map::new())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Field;

    fn policy_spec() -> Spec {
        Spec::new("policy", "Policy.")
            .field(Field::texts("allow", "Allowed.", 4, (1, 9)).narrows(Narrow::Within))
            .field(Field::texts("deny", "Denied.", 4, (1, 9)).narrows(Narrow::Adds))
            .field(Field::int("most", "Most.", 1, 100).narrows(Narrow::AtMost))
            .field(Field::int("least", "Least.", 1, 100).narrows(Narrow::AtLeast))
            .field(Field::flag("quiet", "Not narrowable."))
    }

    fn command() -> Spec {
        Spec::new("go", "Go.")
            .field(Field::texts("allow", "Allowed.", 4, (1, 9)))
            .field(Field::texts("deny", "Denied.", 4, (1, 9)))
            .field(Field::int("most", "Most.", 1, 100))
            .field(Field::int("least", "Least.", 1, 100))
    }

    fn merged(policy: Value, request: Value) -> Result<Value, String> {
        let policy = check(&policy_spec(), &policy)?;
        let Value::Object(input) = request else {
            return Err("no".to_owned());
        };
        let request = command().check(input)?;
        narrow(&policy_spec(), &policy, &command(), request).map(|a| a.to_value())
    }

    #[test]
    fn a_request_tightens_the_policy() {
        let policy = json!({"allow": ["a", "b"], "deny": ["x"], "most": 10, "least": 5});
        assert_eq!(
            merged(policy.clone(), json!({})).unwrap(),
            json!({"allow": ["a", "b"], "deny": ["x"], "most": 10, "least": 5})
        );
        assert_eq!(
            merged(
                policy.clone(),
                json!({"allow": ["b"], "deny": ["y", "x"], "most": 3, "least": 9})
            )
            .unwrap(),
            json!({"allow": ["b"], "deny": ["x", "y"], "most": 3, "least": 9})
        );
        assert_eq!(
            merged(json!({}), json!({"allow": ["c"]})).unwrap(),
            json!({"allow": ["c"]})
        );
    }

    #[test]
    fn a_request_cannot_loosen_the_policy() {
        let policy = json!({"allow": ["a"], "most": 10, "least": 5});
        for loose in [
            json!({"allow": ["a", "c"]}),
            json!({"most": 11}),
            json!({"least": 4}),
        ] {
            let why = merged(policy.clone(), loose).unwrap_err();
            assert!(why.contains("may only narrow the policy"), "{why}");
        }
    }

    #[test]
    fn policies_are_read_and_checked() {
        assert_eq!(read(r#"{"most": 3}"#).unwrap(), json!({"most": 3}));
        assert!(read("[1]").unwrap_err().contains("not a JSON object"));
        assert!(read("{").unwrap_err().contains("not JSON"));
        assert!(
            read("@/no/such/policy")
                .unwrap_err()
                .contains("cannot read")
        );
        assert!(
            check(&policy_spec(), &json!({"nope": 1}))
                .unwrap_err()
                .contains("nope")
        );
        assert!(check(&policy_spec(), &json!({"most": 0})).is_err());
    }
}
