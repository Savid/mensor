//! Commands and their inputs, described once. The same description checks every request and prints the JSON Schema,
//! so what `schema` promises and what a request may carry cannot drift apart.

use serde_json::{Map, Value, json};

/// What a field holds, with its bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A string of `min` to `max` characters (Unicode scalar values, as JSON Schema's `minLength` and `maxLength`
    /// count them). With `line`, it holds no control characters other than tab.
    Text {
        /// Fewest characters.
        min: usize,
        /// Most characters.
        max: usize,
        /// Whether it is one line.
        line: bool,
    },
    /// An integer from `min` to `max`.
    Int {
        /// The least value.
        min: u64,
        /// The greatest value.
        max: u64,
    },
    /// True or false; on the command line, present or absent.
    Flag,
    /// One of these words.
    Choice(&'static [&'static str]),
    /// A list of `min` to `max` strings, each of `each.0` to `each.1` characters, and with `line`, of one line as a
    /// `Text`'s is.
    Texts {
        /// Fewest strings.
        min: usize,
        /// Most strings.
        max: usize,
        /// Fewest and most characters in each.
        each: (usize, usize),
        /// Whether each is one line.
        line: bool,
    },
    /// A list of `min` to `max` closed objects, each holding only `fields`, its required ones always: a list of
    /// commands to run in turn, say, each checked again against its own command when it runs.
    Objects {
        /// Fewest objects.
        min: usize,
        /// Most objects.
        max: usize,
        /// The fields each object may hold.
        fields: Vec<Field>,
    },
}

/// One field of a request or the policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    /// The field's name, in JSON and as `--NAME` on the command line.
    pub name: &'static str,
    /// What the field is for, for the schema.
    pub about: &'static str,
    /// What values it takes.
    pub kind: Kind,
    /// Whether a request must carry it.
    pub required: bool,
}

impl Field {
    /// A text field of `min` to `max` characters, of any number of lines.
    pub fn text(name: &'static str, about: &'static str, min: usize, max: usize) -> Field {
        Field::new(
            name,
            about,
            Kind::Text {
                min,
                max,
                line: false,
            },
        )
    }

    /// A text of one line: no newline or other control character but tab.
    pub fn line(name: &'static str, about: &'static str, min: usize, max: usize) -> Field {
        Field::new(
            name,
            about,
            Kind::Text {
                min,
                max,
                line: true,
            },
        )
    }

    /// An integer field from `min` to `max`.
    pub fn int(name: &'static str, about: &'static str, min: u64, max: u64) -> Field {
        Field::new(name, about, Kind::Int { min, max })
    }

    /// A flag field.
    pub fn flag(name: &'static str, about: &'static str) -> Field {
        Field::new(name, about, Kind::Flag)
    }

    /// A field that takes one of `words`.
    pub fn choice(
        name: &'static str,
        about: &'static str,
        words: &'static [&'static str],
    ) -> Field {
        Field::new(name, about, Kind::Choice(words))
    }

    /// A list of 1 to `max` strings of `each.0` to `each.1` characters, each one line.
    pub fn texts(
        name: &'static str,
        about: &'static str,
        max: usize,
        each: (usize, usize),
    ) -> Field {
        Field::new(
            name,
            about,
            Kind::Texts {
                min: 1,
                max,
                each,
                line: true,
            },
        )
    }

    /// A program's 1 to `max` arguments, each of `each.0` to `each.1` characters and any number of lines, as a script is.
    pub fn argv(
        name: &'static str,
        about: &'static str,
        max: usize,
        each: (usize, usize),
    ) -> Field {
        Field::new(
            name,
            about,
            Kind::Texts {
                min: 1,
                max,
                each,
                line: false,
            },
        )
    }

    /// A list of 1 to `max` objects holding `fields`.
    pub fn objects(
        name: &'static str,
        about: &'static str,
        max: usize,
        fields: Vec<Field>,
    ) -> Field {
        Field::new(
            name,
            about,
            Kind::Objects {
                min: 1,
                max,
                fields,
            },
        )
    }

    fn new(name: &'static str, about: &'static str, kind: Kind) -> Field {
        Field {
            name,
            about,
            kind,
            required: false,
        }
    }

    /// Makes the field required.
    #[must_use]
    pub fn required(mut self) -> Field {
        self.required = true;
        self
    }

    /// The field's JSON Schema.
    fn schema(&self) -> Value {
        let mut s = match &self.kind {
            Kind::Text { min, max, line } => text_schema((*min, *max), *line),
            Kind::Int { min, max } => json!({"type": "integer", "minimum": min, "maximum": max}),
            Kind::Flag => json!({"type": "boolean"}),
            Kind::Choice(words) => json!({"type": "string", "enum": words}),
            Kind::Texts {
                min,
                max,
                each,
                line,
            } => json!({
                "type": "array", "minItems": min, "maxItems": max, "items": text_schema(*each, *line),
            }),
            Kind::Objects { min, max, fields } => json!({
                "type": "array", "minItems": min, "maxItems": max, "items": object_schema(fields),
            }),
        };
        s["description"] = json!(self.about);
        s
    }

    /// Checks one value against the field, and writes an integer given as `2000.0`, which JSON Schema takes for one, as
    /// `2000`; the error says what the field takes.
    fn check(&self, value: &mut Value) -> Result<(), String> {
        let name = self.name;
        match (&self.kind, value) {
            (Kind::Text { min, max, line }, Value::String(s)) => {
                check_text(name, s, (*min, *max), *line)
            }
            (Kind::Int { min, max }, Value::Number(n)) => {
                let float = || n.as_f64()?.to_string().parse().ok();
                match n.as_u64().or_else(float) {
                    Some(v) if (*min..=*max).contains(&v) => {
                        *n = v.into();
                        Ok(())
                    }
                    _ => Err(format!("{name} takes an integer from {min} to {max}")),
                }
            }
            (Kind::Flag, Value::Bool(_)) => Ok(()),
            (Kind::Choice(words), Value::String(s)) if words.contains(&s.as_str()) => Ok(()),
            (Kind::Choice(words), _) => Err(format!("{name} takes one of {}", words.join(", "))),
            (
                Kind::Texts {
                    min,
                    max,
                    each,
                    line,
                },
                Value::Array(items),
            ) => {
                if !(*min..=*max).contains(&items.len()) {
                    return Err(format!("{name} takes {min} to {max} texts"));
                }
                for (i, item) in items.iter().enumerate() {
                    let name = format!("{name}[{i}]");
                    let text = item
                        .as_str()
                        .ok_or_else(|| format!("{name} is not a string"))?;
                    check_text(&name, text, *each, *line)?;
                }
                Ok(())
            }
            (Kind::Objects { min, max, fields }, Value::Array(items)) => {
                if !(*min..=*max).contains(&items.len()) {
                    return Err(format!("{name} takes {min} to {max} objects"));
                }
                for (i, item) in items.iter_mut().enumerate() {
                    let Value::Object(item) = item else {
                        return Err(format!("{name}[{i}] is not an object"));
                    };
                    check_object("", fields, item).map_err(|why| format!("{name}[{i}]: {why}"))?;
                }
                Ok(())
            }
            (Kind::Objects { .. }, _) => Err(format!("{name} takes a list of objects")),
            (Kind::Text { .. }, _) => Err(format!("{name} takes a string")),
            (Kind::Int { min, max }, _) => {
                Err(format!("{name} takes an integer from {min} to {max}"))
            }
            (Kind::Flag, _) => Err(format!("{name} takes true or false")),
            (Kind::Texts { .. }, _) => Err(format!("{name} takes a list of strings")),
        }
    }
}

/// A string's JSON Schema: `bounds` its fewest and most characters, and with `line` no control character but tab.
fn text_schema(bounds: (usize, usize), line: bool) -> Value {
    let mut s = json!({"type": "string", "minLength": bounds.0, "maxLength": bounds.1});
    if line {
        s["pattern"] = json!("^[^\\u0000-\\u0008\\u000a-\\u001f\\u007f-\\u009f]*$");
    }
    s
}

/// Checks `text` as [`text_schema`] describes it.
fn check_text(
    name: &str,
    text: &str,
    (min, max): (usize, usize),
    line: bool,
) -> Result<(), String> {
    if !(min..=max).contains(&text.chars().count()) {
        return Err(format!("{name} takes {min} to {max} characters"));
    }
    if line && text.chars().any(|c| c.is_control() && c != '\t') {
        return Err(format!("{name} takes one line, without control characters"));
    }
    Ok(())
}

/// One command: its name, what it does, its fields, and which field, if any, takes the command line's operands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spec {
    /// The command's name.
    pub name: &'static str,
    /// What the command does, for the schema and usage.
    pub about: &'static str,
    /// The fields a request may carry.
    pub fields: Vec<Field>,
    /// The field that takes the command line's operands, if any.
    pub operand: Option<&'static str>,
    /// Whether it is for a mind the caller works for to choose. One that is not is for the caller itself.
    pub offered: bool,
}

impl Spec {
    /// A command with no fields.
    pub fn new(name: &'static str, about: &'static str) -> Spec {
        Spec {
            name,
            about,
            fields: Vec::new(),
            operand: None,
            offered: true,
        }
    }

    /// Keeps the command for the caller itself, as one whose input a mind must never see: `schema` says so.
    #[must_use]
    pub fn unoffered(mut self) -> Spec {
        self.offered = false;
        self
    }

    /// The command with this field too.
    #[must_use]
    pub fn field(mut self, field: Field) -> Spec {
        self.fields.push(field);
        self
    }

    /// Makes `name`, one of the fields, take the command line's operands.
    #[must_use]
    pub fn operand(mut self, name: &'static str) -> Spec {
        self.operand = Some(name);
        self
    }

    /// The field called `name`, if there is one.
    pub fn find(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// The command's input as JSON Schema.
    pub fn schema(&self) -> Value {
        let mut schema = json!({
            "name": self.name,
            "description": self.about,
            "input": self.input_schema(),
        });
        if !self.offered {
            schema["offered"] = json!(false);
        }
        schema
    }

    /// The input object's JSON Schema: closed, each field bounded.
    pub fn input_schema(&self) -> Value {
        object_schema(&self.fields)
    }

    /// Checks a request's input: every field known, every required one present, every value within its bounds.
    pub fn check(&self, mut input: Map<String, Value>) -> Result<Args, String> {
        check_object(&format!("{} ", self.name), &self.fields, &mut input)?;
        Ok(Args(input))
    }
}

/// A closed object holding `fields`, as JSON Schema.
fn object_schema(fields: &[Field]) -> Value {
    let properties: Map<String, Value> = fields
        .iter()
        .map(|f| (f.name.to_owned(), f.schema()))
        .collect();
    let required: Vec<&str> = fields
        .iter()
        .filter(|f| f.required)
        .map(|f| f.name)
        .collect();
    json!({"type": "object", "properties": properties, "required": required,
           "additionalProperties": false})
}

/// Checks each of `fields` in `input`, every required one present; `who` begins the error of a field unknown or
/// missing.
fn check_object(who: &str, fields: &[Field], input: &mut Map<String, Value>) -> Result<(), String> {
    if let Some(unknown) = input
        .keys()
        .find(|k| !fields.iter().any(|f| f.name == k.as_str()))
    {
        let takes: Vec<&str> = fields.iter().map(|f| f.name).collect();
        return Err(match takes.as_slice() {
            [] => format!("{who}takes no input; {unknown:?} is not one"),
            _ => format!(
                "{who}takes only {}; {unknown:?} is not one",
                takes.join(", ")
            ),
        });
    }
    for field in fields {
        match input.get_mut(field.name) {
            Some(value) => field.check(value)?,
            None if field.required => return Err(format!("{who}needs {}", field.name)),
            None => {}
        }
    }
    Ok(())
}

/// A request's input, checked against its command's `Spec`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Args(pub(crate) Map<String, Value>);

impl Args {
    /// The checked input as a JSON object.
    pub fn to_value(&self) -> Value {
        Value::Object(self.0.clone())
    }

    /// A text field's value, if given.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(Value::as_str)
    }

    /// An integer field's value, if given.
    pub fn int(&self, name: &str) -> Option<u64> {
        self.0.get(name).and_then(Value::as_u64)
    }

    /// Whether a flag is set; false when absent.
    pub fn flag(&self, name: &str) -> bool {
        self.0.get(name).and_then(Value::as_bool).unwrap_or(false)
    }

    /// A list's strings; none when absent.
    pub fn texts(&self, name: &str) -> Vec<&str> {
        self.0
            .get(name)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    /// A list of objects' items, each as given; none when absent.
    pub fn objects(&self, name: &str) -> Vec<Map<String, Value>> {
        self.0
            .get(name)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| i.as_object().cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether the field was given.
    pub fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }
}

/// Turns a command's command-line arguments into its input object: `--name value` for each field, a list's option
/// repeated, a flag alone, and, from the first operand on, every argument as the operand field's: a list's items, or a
/// text's words joined by single spaces. One of the command's options there is more likely misplaced than meant, so it is
/// refused, unless `--` begins the operands.
pub fn from_command_line(spec: &Spec, args: &[String]) -> Result<Map<String, Value>, String> {
    let mut input = Map::new();
    let mut operands: Vec<&str> = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if !operands.is_empty() {
            if arg
                .strip_prefix("--")
                .is_some_and(|name| spec.find(name).is_some())
            {
                return Err(format!(
                    "{arg} comes after {:?}, which begins the operands: give options first, or `--` before the \
                     operands if it is one of them",
                    operands[0]
                ));
            }
            operands.push(arg);
            continue;
        }
        if arg == "--" {
            operands.extend(rest.by_ref().map(String::as_str));
            break;
        }
        let Some(name) = arg.strip_prefix("--") else {
            operands.push(arg);
            continue;
        };
        let field = spec
            .find(name)
            .ok_or_else(|| format!("{} has no option --{name}", spec.name))?;
        let mut value = || {
            rest.next()
                .map(String::as_str)
                .ok_or_else(|| format!("--{name} needs a value"))
        };
        match &field.kind {
            Kind::Flag => {
                input.insert(name.to_owned(), Value::Bool(true));
            }
            Kind::Texts { .. } => {
                let item = Value::String(value()?.to_owned());
                match input
                    .entry(name.to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()))
                {
                    Value::Array(items) => items.push(item),
                    _ => return Err(format!("--{name} given twice")),
                }
            }
            kind => {
                let v = scalar(kind, name, value()?)?;
                if input.insert(name.to_owned(), v).is_some() {
                    return Err(format!("--{name} given twice"));
                }
            }
        }
    }
    if !operands.is_empty() {
        let name = spec
            .operand
            .ok_or_else(|| format!("{} takes no operands", spec.name))?;
        let field = spec
            .find(name)
            .ok_or_else(|| format!("{} names an operand field it lacks", spec.name))?;
        if input.contains_key(name) {
            return Err(format!("{name} given both as --{name} and as an operand"));
        }
        let value = match (&field.kind, operands.as_slice()) {
            (Kind::Texts { .. }, all) => {
                Value::Array(all.iter().map(|s| Value::String((*s).to_owned())).collect())
            }
            // A text's operands are its words, joined by single spaces.
            (Kind::Text { .. }, words) => Value::String(words.join(" ")),
            (kind, [one]) => scalar(kind, name, one)?,
            _ => return Err(format!("{} takes one operand, its {name}", spec.name)),
        };
        input.insert(name.to_owned(), value);
    }
    Ok(input)
}

fn scalar(kind: &Kind, name: &str, text: &str) -> Result<Value, String> {
    match kind {
        Kind::Int { .. } => text
            .parse::<u64>()
            .map(Value::from)
            .map_err(|_| format!("--{name} takes an integer, not {text:?}")),
        Kind::Objects { .. } => serde_json::from_str(text)
            .map_err(|e| format!("--{name} takes a JSON list of objects: {e}")),
        _ => Ok(Value::String(text.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Spec {
        Spec::new("send", "Type keys.")
            .field(Field::line("keys", "The keys.", 1, 8).required())
            .field(Field::texts("guard", "Guards.", 2, (1, 5)))
            .field(Field::int("quiet_ms", "Quiet.", 10, 100))
            .field(Field::flag("enter", "Enter after."))
            .field(Field::choice("mode", "Mode.", &["a", "b"]))
            .operand("keys")
    }

    fn obj(v: Value) -> Map<String, Value> {
        match v {
            Value::Object(m) => m,
            _ => Map::new(),
        }
    }

    #[test]
    fn requests_are_checked_against_the_spec() {
        let s = spec();
        let ok = s
            .check(obj(
                json!({"keys": "ls", "guard": ["y/n"], "quiet_ms": 50, "enter": true}),
            ))
            .unwrap();
        assert_eq!(
            (
                ok.text("keys"),
                ok.texts("guard"),
                ok.int("quiet_ms"),
                ok.flag("enter")
            ),
            (Some("ls"), vec!["y/n"], Some(50), true)
        );
        let bad = |v: Value| s.check(obj(v)).unwrap_err();
        assert!(bad(json!({})).contains("needs keys"));
        assert!(bad(json!({"keys": "ls", "colour": 1})).contains("takes only keys, guard"));
        assert!(bad(json!({"keys": "123456789"})).contains("1 to 8 characters"));
        assert!(bad(json!({"keys": "a\nb"})).contains("one line"));
        assert!(
            bad(json!({"keys": "a", "guard": ["b", "c\nd"]})).contains("guard[1] takes one line")
        );
        assert!(bad(json!({"keys": "a", "quiet_ms": 101})).contains("10 to 100"));
        assert!(bad(json!({"keys": "a", "quiet_ms": -1})).contains("10 to 100"));
        assert!(bad(json!({"keys": "a", "guard": ["1", "2", "3"]})).contains("1 to 2 texts"));
        assert!(bad(json!({"keys": "a", "guard": ["toolong"]})).contains("1 to 5 characters"));
        assert!(bad(json!({"keys": "a", "mode": "c"})).contains("one of a, b"));
        assert!(bad(json!({"keys": "a", "enter": 1})).contains("true or false"));
        assert!(s.check(obj(json!({"keys": "a\tb"}))).is_ok());
        // An integer to JSON Schema, and to who reads it.
        let float = s
            .check(obj(json!({"keys": "a", "quiet_ms": 20.0})))
            .unwrap();
        assert_eq!(float.to_value()["quiet_ms"], json!(20));
        assert!(bad(json!({"keys": "a", "quiet_ms": 20.5})).contains("10 to 100"));
    }

    #[test]
    fn a_length_counts_characters_as_the_schema_does() {
        let s = spec();
        // Eight 'é' are 16 bytes, past the bound in bytes but within maxLength's 8 characters.
        assert!(s.check(obj(json!({"keys": "é".repeat(8)}))).is_ok());
        assert!(s.check(obj(json!({"keys": "é".repeat(9)}))).is_err());
        assert!(
            s.check(obj(json!({"keys": "a", "guard": ["ééééé"]})))
                .is_ok()
        );
        assert!(
            s.check(obj(json!({"keys": "a", "guard": ["éééééé"]})))
                .is_err()
        );
    }

    #[test]
    fn a_list_of_objects_checks_each_object_and_its_fields() {
        let s = Spec::new("steps", "Steps.").field(
            Field::objects(
                "steps",
                "Steps.",
                2,
                vec![
                    Field::choice("cmd", "Command.", &["a", "b"]).required(),
                    Field::int("n", "N.", 1, 9),
                ],
            )
            .required(),
        );
        let ok = s
            .check(obj(json!({"steps": [{"cmd": "a"}, {"cmd": "b", "n": 2}]})))
            .unwrap();
        assert_eq!(ok.objects("steps")[1]["n"], json!(2));
        let bad = |v: Value| s.check(obj(json!({ "steps": v }))).unwrap_err();
        assert!(bad(json!([])).contains("1 to 2 objects"));
        assert!(bad(json!([{"cmd": "a"}, {"cmd": "a"}, {"cmd": "a"}])).contains("1 to 2 objects"));
        assert!(bad(json!(["a"])).contains("steps[0] is not an object"));
        assert!(bad(json!([{"cmd": "a"}, {"n": 1}])).contains("steps[1]: needs cmd"));
        assert!(bad(json!([{"cmd": "a", "x": 1}])).contains("takes only cmd, n"));
        assert!(bad(json!([{"cmd": "a", "n": 10}])).contains("1 to 9"));
        let items = &s.schema()["input"]["properties"]["steps"]["items"];
        assert_eq!(items["additionalProperties"], json!(false));
        assert_eq!(items["required"], json!(["cmd"]));
        let line = from_command_line(&s, &["--steps".to_owned(), r#"[{"cmd":"a"}]"#.to_owned()]);
        assert_eq!(
            Value::Object(line.unwrap()),
            json!({"steps": [{"cmd": "a"}]})
        );
    }

    #[test]
    fn the_schema_carries_every_bound() {
        let schema = spec().schema();
        let input = &schema["input"];
        assert_eq!(input["additionalProperties"], json!(false));
        assert_eq!(input["required"], json!(["keys"]));
        assert_eq!(input["properties"]["keys"]["maxLength"], json!(8));
        assert_eq!(input["properties"]["quiet_ms"]["maximum"], json!(100));
        assert_eq!(input["properties"]["guard"]["maxItems"], json!(2));
        assert_eq!(input["properties"]["guard"]["items"]["maxLength"], json!(5));
        let line = "^[^\\u0000-\\u0008\\u000a-\\u001f\\u007f-\\u009f]*$";
        assert_eq!(
            input["properties"]["guard"]["items"]["pattern"],
            json!(line)
        );
        assert_eq!(input["properties"]["mode"]["enum"], json!(["a", "b"]));
    }

    #[test]
    fn command_lines_become_input() {
        let s = spec();
        let args = |a: &[&str]| -> Vec<String> { a.iter().map(|s| (*s).to_owned()).collect() };
        let input = from_command_line(
            &s,
            &args(&[
                "--guard",
                "y/n",
                "--guard",
                "sure",
                "--quiet_ms",
                "20",
                "--enter",
                "-x",
                "--other",
            ]),
        )
        .unwrap();
        // The operand takes everything from its first word on, but what is likely an option out of place.
        assert_eq!(
            Value::Object(input),
            json!({"guard": ["y/n", "sure"], "quiet_ms": 20, "enter": true, "keys": "-x --other"})
        );
        let misplaced = from_command_line(&s, &args(&["ls", "--mode", "a"]));
        assert!(misplaced.unwrap_err().contains("--mode comes after \"ls\""));
        let meant = from_command_line(&s, &args(&["--enter", "--", "ls", "--mode", "a"]));
        assert_eq!(meant.unwrap()["keys"], "ls --mode a");
        assert!(
            from_command_line(&s, &args(&["--nope"]))
                .unwrap_err()
                .contains("no option --nope")
        );
        assert!(
            from_command_line(&s, &args(&["--quiet_ms", "x"]))
                .unwrap_err()
                .contains("integer")
        );
        assert!(
            from_command_line(&s, &args(&["--quiet_ms"]))
                .unwrap_err()
                .contains("needs a value")
        );
        let none = Spec::new("look", "Look.");
        assert!(
            from_command_line(&none, &args(&["x"]))
                .unwrap_err()
                .contains("no operands")
        );
    }
}
