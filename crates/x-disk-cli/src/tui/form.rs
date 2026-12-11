//! A form made from a drive's JSON Schema, and the configuration made back from what was
//! written into it. Nothing here knows a drive by name: a drive the server lists is a form the
//! console draws (`AGENTS.md`, section 3.2).

use crossterm::event::{KeyCode, KeyEvent};
use serde_json::{Map, Value};

use super::input::TextField;

/// What a field takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A line of text.
    Text,
    /// A credential: shown as stars. The server keeps what is written encrypted, or what is
    /// written is a reference to a secret it keeps, `secret://<key>`.
    Secret,
    /// A number.
    Number,
    /// On or off.
    Flag,
    /// One of the ones the schema lists.
    Choice(Vec<String>),
}

impl Kind {
    pub(crate) fn is_secret(&self) -> bool {
        matches!(self, Self::Secret)
    }
}

/// One field of the form, as the schema says of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Field {
    /// The key of the configuration that what is written goes to.
    pub(crate) name: String,
    /// What the schema says the field is for.
    pub(crate) description: Option<String>,
    pub(crate) kind: Kind,
    /// Left empty, it goes in as `null`.
    pub(crate) nullable: bool,
    /// It cannot be left empty.
    pub(crate) required: bool,
    /// The server keeps a value for it already, which stays while the field is left empty.
    pub(crate) kept: bool,
}

/// What is written in a field.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Written {
    /// What was typed, a secret shown as stars.
    Text(TextField),
    Flag(bool),
    /// Which of the choices, once one is.
    Choice(Option<usize>),
}

impl Written {
    pub(crate) fn text(&self) -> Option<&TextField> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    /// What a field starts as: a flag as its default has it, or off; a choice with none made;
    /// text with the default in it, or empty.
    fn blank(kind: &Kind, default: Option<&Value>) -> Self {
        match kind {
            Kind::Flag => Self::Flag(default.and_then(Value::as_bool).unwrap_or(false)),
            Kind::Choice(_) => Self::Choice(None),
            kind => {
                let said = match default {
                    Some(Value::String(said)) => said.clone(),
                    Some(Value::Number(said)) => said.to_string(),
                    _ => String::new(),
                };
                Self::Text(TextField::new(said, kind.is_secret()))
            }
        }
    }
}

/// A drive's configuration as a form: a field for each of the schema's properties, in the order
/// they are written down.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Form {
    pub(crate) fields: Vec<Field>,
    written: Vec<Written>,
}

impl Form {
    /// The form the `config_schema` of a drive asks for.
    pub(crate) fn of(schema: &Value) -> Self {
        let mut form = Self::default();
        for (name, property) in properties(schema) {
            let nullable = types(property).contains(&"null");
            let field = Field {
                name: name.clone(),
                description: property
                    .get("description")
                    .and_then(Value::as_str)
                    .map(String::from),
                kind: kind(property, schema),
                nullable,
                required: schema
                    .get("required")
                    .and_then(Value::as_array)
                    .is_some_and(|required| required.iter().any(|said| said == name)),
                kept: false,
            };
            let written = Written::blank(&field.kind, property.get("default"));
            form.fields.push(field);
            form.written.push(written);
        }
        form
    }

    /// A form of these fields, in this order, with nothing written in them: for what the
    /// server takes as it is, a secret or a proxy, whose fields are not a drive's to say.
    pub(crate) fn the(fields: Vec<Field>) -> Self {
        let written = fields
            .iter()
            .map(|field| Written::blank(&field.kind, None))
            .collect();
        Self { fields, written }
    }

    pub(crate) fn len(&self) -> usize {
        self.fields.len()
    }

    pub(crate) fn field(&self, at: usize) -> &Field {
        &self.fields[at]
    }

    pub(crate) fn written(&self, at: usize) -> &Written {
        &self.written[at]
    }

    /// What the field at `at` shows, for a field that is not written into: a flag as checked
    /// or not, a choice as the one chosen.
    pub(crate) fn shown(&self, at: usize) -> Option<String> {
        match (&self.fields[at].kind, &self.written[at]) {
            (_, Written::Text(_)) => None,
            (_, Written::Flag(on)) => Some(if *on { "[x]" } else { "[ ]" }.to_string()),
            (Kind::Choice(choices), Written::Choice(Some(picked))) => Some(format!(
                "<{}>",
                choices.get(*picked).map_or("", String::as_str)
            )),
            (Kind::Choice(_), Written::Choice(None)) => Some("<未选>".to_string()),
            _ => None,
        }
    }

    /// Writes what `config` has into the fields of its name; the others are left as they are.
    pub(crate) fn fill(&mut self, config: &Value) {
        for (field, written) in self.rows_mut() {
            let Some(value) = config.get(&field.name) else {
                continue;
            };
            match (&field.kind, written) {
                (Kind::Choice(choices), Written::Choice(picked)) => {
                    *picked = value
                        .as_str()
                        .and_then(|said| choices.iter().position(|choice| choice == said));
                }
                (Kind::Flag, Written::Flag(on)) => *on = value.as_bool().unwrap_or(false),
                (_, Written::Text(text)) => {
                    let said = match value {
                        Value::Null => String::new(),
                        Value::String(said) => said.clone(),
                        other => other.to_string(),
                    };
                    *text = TextField::new(said, field.kind.is_secret());
                }
                _ => {}
            }
        }
    }

    /// The fields the server keeps a value for, as `MountConfigSnapshot` says of them
    /// (`vfs-semantics.md`, section 7). They start empty, and say that what the server has
    /// stays while they are.
    pub(crate) fn kept(&mut self, redacted: &[String]) {
        for (field, written) in self.rows_mut() {
            field.kept = redacted.contains(&field.name);
            if field.kept {
                if let Written::Text(text) = written {
                    *text = TextField::new("", true);
                }
            }
        }
    }

    /// Chooses `picked` of the choices of the field at `at`, as what a new one starts as.
    pub(crate) fn choose(&mut self, at: usize, picked: Option<usize>) {
        if let Some(Written::Choice(chosen)) = self.written.get_mut(at) {
            *chosen = picked;
        }
    }

    /// Gives a key to the field at `at`; `false` when the key is not the field's to take, which
    /// leaves it to whatever is around the form.
    pub(crate) fn take(&mut self, at: usize, key: KeyEvent) -> bool {
        let choices = match &self.fields[at].kind {
            Kind::Choice(choices) => Some(choices.len()),
            _ => None,
        };
        match &mut self.written[at] {
            Written::Text(text) => text.take(key),
            Written::Flag(on) => {
                if key.code == KeyCode::Char(' ') {
                    *on = !*on;
                    true
                } else {
                    false
                }
            }
            Written::Choice(picked) => {
                let Some(count) = choices.filter(|count| *count > 0) else {
                    return false;
                };
                // Round the choices, from whichever is chosen, or from an end when none is.
                let step = match key.code {
                    KeyCode::Char(' ') | KeyCode::Right | KeyCode::Down => 1,
                    KeyCode::Left | KeyCode::Up => -1,
                    _ => return false,
                };
                let now = picked.unwrap_or(if step > 0 { count - 1 } else { 0 });
                *picked = Some((now as i64 + step).rem_euclid(count as i64) as usize);
                true
            }
        }
    }

    /// What the field at `at` shows a secret's reference as.
    pub(crate) fn takes_secret(&self, at: usize) -> bool {
        self.fields[at].kind.is_secret()
    }

    /// Writes a reference to the secret `key` of the server into the field at `at`.
    pub(crate) fn refer_to(&mut self, at: usize, key: &str) {
        if self.takes_secret(at) {
            if let Written::Text(text) = &mut self.written[at] {
                *text = TextField::new(format!("secret://{key}"), true);
            }
        }
    }

    /// What is wrong with what was written, when something is: a field that cannot be left
    /// empty, or a number that is not one.
    pub(crate) fn wrong(&self) -> Option<String> {
        self.wrong_as(|field| field.name.clone())
    }

    /// What is wrong with what was written, naming each field as `called` says it on the
    /// screen.
    pub(crate) fn wrong_as(&self, called: impl Fn(&Field) -> String) -> Option<String> {
        for (field, written) in self.rows() {
            match written {
                Written::Text(text) => {
                    let said = text.value().trim();
                    if said.is_empty() {
                        if field.required && !field.kept {
                            return Some(format!("{} 还没有填", called(field)));
                        }
                    } else if field.kind == Kind::Number && number(said).is_none() {
                        return Some(format!("{} 不是一个数字：{said}", called(field)));
                    }
                }
                Written::Choice(None) if field.required => {
                    return Some(format!("{} 还没有选", called(field)));
                }
                _ => {}
            }
        }
        None
    }

    /// The configuration: what was written, read the way the schema says. A field left empty
    /// is `null` where that is allowed, nothing where it is not, and an empty secret where the
    /// server keeps one.
    pub(crate) fn config(&self) -> Map<String, Value> {
        let mut config = Map::new();
        for (field, written) in self.rows() {
            let value = match written {
                Written::Flag(on) => Value::Bool(*on),
                Written::Choice(Some(at)) => match &field.kind {
                    Kind::Choice(choices) => choices
                        .get(*at)
                        .map_or(Value::Null, |said| Value::String(said.clone())),
                    _ => continue,
                },
                Written::Choice(None) => match &field.kind {
                    Kind::Choice(_) if field.nullable => Value::Null,
                    _ => continue,
                },
                Written::Text(text) => {
                    let said = text.value().trim();
                    if said.is_empty() {
                        if field.kept {
                            Value::String(String::new())
                        } else if field.nullable {
                            Value::Null
                        } else {
                            continue;
                        }
                    } else if field.kind == Kind::Number {
                        number(said).unwrap_or(Value::Null)
                    } else {
                        Value::String(said.to_string())
                    }
                }
            };
            config.insert(field.name.clone(), value);
        }
        config
    }

    fn rows(&self) -> impl Iterator<Item = (&Field, &Written)> {
        self.fields.iter().zip(self.written.iter())
    }

    fn rows_mut(&mut self) -> impl Iterator<Item = (&mut Field, &mut Written)> {
        self.fields.iter_mut().zip(self.written.iter_mut())
    }
}

/// The schema's properties in the order they are written down.
fn properties(schema: &Value) -> Vec<(&String, &Value)> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.iter().collect())
        .unwrap_or_default()
}

/// The types a property can be.
fn types(property: &Value) -> Vec<&str> {
    match property.get("type") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn kind(property: &Value, schema: &Value) -> Kind {
    if let Some(choices) = property.get("enum").and_then(Value::as_array) {
        let choices = choices
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect::<Vec<_>>();
        if !choices.is_empty() {
            return Kind::Choice(choices);
        }
    }
    let said = types(property);
    if said.contains(&"boolean") {
        return Kind::Flag;
    }
    if said
        .iter()
        .any(|said| *said == "integer" || *said == "number")
    {
        return Kind::Number;
    }
    if is_secret(property, schema) {
        return Kind::Secret;
    }
    Kind::Text
}

/// Whether the schema says a property is a credential: by its `format`, here or in a branch of
/// it, or by the format of what it refers to among the schema's definitions. The four are what
/// the gateway writes, and the console's `SchemaDriverForm` reads the same.
fn is_secret(property: &Value, schema: &Value) -> bool {
    let branches = || {
        ["allOf", "anyOf", "oneOf"]
            .iter()
            .filter_map(|key| property.get(key).and_then(Value::as_array))
            .flatten()
    };
    let says_password =
        |part: &Value| part.get("format").and_then(Value::as_str) == Some("password");
    if says_password(property) || branches().any(says_password) {
        return true;
    }
    let definitions = schema.get("definitions").or_else(|| schema.get("$defs"));
    let to_a_password = |reference: &str| {
        let named = reference.rsplit('/').next().unwrap_or_default();
        named == "SecretString"
            || definitions
                .and_then(|definitions| definitions.get(named))
                .is_some_and(says_password)
    };
    property
        .get("$ref")
        .and_then(Value::as_str)
        .is_some_and(to_a_password)
        || branches()
            .filter_map(|part| part.get("$ref").and_then(Value::as_str))
            .any(to_a_password)
}

/// The number `said` is, as JSON has it.
fn number(said: &str) -> Option<Value> {
    if let Ok(whole) = said.parse::<i64>() {
        return Some(Value::from(whole));
    }
    if let Ok(whole) = said.parse::<u64>() {
        return Some(Value::from(whole));
    }
    said.parse::<f64>()
        .ok()
        .filter(|said| said.is_finite())
        .map(Value::from)
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyModifiers;
    use x_disk_drivers::builtin_driver_schema_descriptors;

    use super::*;

    fn plain(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Where in the form the field of a configuration key is.
    fn at(form: &Form, name: &str) -> usize {
        form.fields
            .iter()
            .position(|field| field.name == name)
            .unwrap_or_else(|| panic!("{name} is a field"))
    }

    fn kinds(schema: &Value) -> Vec<(String, Kind)> {
        Form::of(schema)
            .fields
            .into_iter()
            .map(|field| (field.name, field.kind))
            .collect()
    }

    fn as_json(form: &Form) -> Value {
        Value::Object(form.config())
    }

    fn schema_of(kind: x_disk_spec::DriverKind) -> Value {
        builtin_driver_schema_descriptors()
            .into_iter()
            .find(|schema| schema.kind == kind)
            .expect("the drive is listed")
            .config_schema
    }

    /// Every drive the server lists is a form, with a field for each of its properties in the
    /// order they are written down, and each marked as required as the schema says.
    #[test]
    fn every_drive_the_server_lists_is_a_form() {
        for schema in builtin_driver_schema_descriptors() {
            let form = Form::of(&schema.config_schema);
            let properties = schema.config_schema["properties"]
                .as_object()
                .expect("a drive's schema has properties");
            let names: Vec<_> = form.fields.iter().map(|field| field.name.clone()).collect();
            assert_eq!(names, properties.keys().cloned().collect::<Vec<_>>());
            for field in &form.fields {
                let required = schema.config_schema["required"]
                    .as_array()
                    .is_some_and(|required| required.iter().any(|said| said == &field.name));
                assert_eq!(field.required, required, "{:?}.{}", schema.kind, field.name);
            }
        }

        let s3 = Form::of(&schema_of(x_disk_spec::DriverKind::S3));
        assert_eq!(
            kinds(&schema_of(x_disk_spec::DriverKind::S3)),
            [
                ("access_key_id".to_string(), Kind::Text),
                ("bucket".to_string(), Kind::Text),
                ("enable_direct_link".to_string(), Kind::Flag),
                ("endpoint".to_string(), Kind::Text),
                ("prefix".to_string(), Kind::Text),
                ("region".to_string(), Kind::Text),
                // Through the reference to the definition that says `password`.
                ("secret_access_key".to_string(), Kind::Secret),
            ]
        );
        // The optional prefix can be left out; the credential cannot.
        let (prefix, secret) = (
            s3.field(at(&s3, "prefix")),
            s3.field(at(&s3, "secret_access_key")),
        );
        assert_eq!((prefix.nullable, prefix.required), (true, false));
        assert_eq!((secret.nullable, secret.required), (false, true));

        let baidu = Form::of(&schema_of(x_disk_spec::DriverKind::Baidu));
        let chunk = baidu.field(at(&baidu, "chunk_size_bytes"));
        let token = baidu.field(at(&baidu, "refresh_token"));
        assert_eq!(chunk.kind, Kind::Number);
        assert_eq!((chunk.nullable, chunk.required), (true, false));
        assert_eq!((token.kind.clone(), token.required), (Kind::Secret, true));

        // A cookie is a credential as much as a key is.
        let quark = Form::of(&schema_of(x_disk_spec::DriverKind::Quark));
        assert_eq!(quark.field(at(&quark, "cookie")).kind, Kind::Secret);
    }

    /// A credential is spelled four ways in a schema, and each of them makes a masked field.
    #[test]
    fn a_credential_is_known_however_the_schema_spells_it() {
        let spelled = |property: Value| {
            let schema = serde_json::json!({
                "type": "object",
                "definitions": {
                    "Password": { "format": "password", "type": "string" },
                    "SecretString": { "type": "string" },
                    "Plain": { "type": "string" }
                },
                "properties": { "credential": property }
            });
            kinds(&schema)[0].1.clone()
        };
        assert_eq!(
            spelled(serde_json::json!({ "type": "string", "format": "password" })),
            Kind::Secret
        );
        for branch in ["allOf", "anyOf", "oneOf"] {
            assert_eq!(
                spelled(
                    serde_json::json!({ "type": "string", branch: [{ "format": "password" }] })
                ),
                Kind::Secret,
                "{branch}"
            );
            assert_eq!(
                spelled(serde_json::json!({ branch: [{ "$ref": "#/definitions/Password" }] })),
                Kind::Secret,
                "{branch}"
            );
        }
        assert_eq!(
            spelled(serde_json::json!({ "$ref": "#/definitions/Password" })),
            Kind::Secret
        );
        // By what the gateway names it, whatever the definition says.
        assert_eq!(
            spelled(serde_json::json!({ "$ref": "#/definitions/SecretString" })),
            Kind::Secret
        );
        // What refers to something else is not a credential.
        assert_eq!(
            spelled(serde_json::json!({ "$ref": "#/definitions/Plain" })),
            Kind::Text
        );
    }

    /// What is written goes in as the schema says to read it: empty is `null` where that is
    /// allowed and nothing where it is not, a number is a number, and a field that cannot be
    /// left empty says so.
    #[test]
    fn what_is_written_goes_in_as_the_schema_says_to_read_it() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" },
                "note": { "type": "string" },
                "prefix": { "type": ["string", "null"] },
                "size": { "type": ["integer", "null"] },
                "ratio": { "type": ["number", "null"] },
                "on": { "type": "boolean", "default": true },
                "way": { "enum": ["auto", "fuse"] }
            }
        });
        let mut form = Form::of(&schema);
        let (name, size, ratio, on, way) = (
            at(&form, "name"),
            at(&form, "size"),
            at(&form, "ratio"),
            at(&form, "on"),
            at(&form, "way"),
        );
        assert_eq!(form.wrong().as_deref(), Some("name 还没有填"));
        form.take(name, plain(KeyCode::Char('a')));
        assert_eq!(form.wrong(), None);
        assert_eq!(
            as_json(&form),
            serde_json::json!({ "name": "a", "prefix": null, "size": null, "ratio": null, "on": true })
        );
        assert_eq!(form.shown(on).as_deref(), Some("[x]"));
        assert_eq!(form.shown(way).as_deref(), Some("<未选>"));

        form.take(size, plain(KeyCode::Char('4')));
        form.take(size, plain(KeyCode::Char('2')));
        form.take(ratio, plain(KeyCode::Char('.')));
        form.take(ratio, plain(KeyCode::Char('5')));
        form.take(on, plain(KeyCode::Char(' ')));
        form.take(way, plain(KeyCode::Char(' ')));
        assert_eq!(form.wrong(), None);
        assert_eq!(
            as_json(&form),
            serde_json::json!({ "name": "a", "prefix": null, "size": 42, "ratio": 0.5, "on": false, "way": "auto" })
        );

        // Round the choices, from the last one back to the first; and a key that is not the
        // field's is left to the form.
        assert!(!form.take(way, plain(KeyCode::Tab)));
        assert!(form.take(way, plain(KeyCode::Left)));
        assert_eq!(form.shown(way).as_deref(), Some("<fuse>"));
        assert!(form.take(way, plain(KeyCode::Right)));
        assert_eq!(as_json(&form)["way"], serde_json::json!("auto"));

        form.take(size, plain(KeyCode::Char('x')));
        assert_eq!(form.wrong().as_deref(), Some("size 不是一个数字：42x"));
    }

    /// A secret the server keeps is left alone while its field is empty, and replaced by what
    /// is written into it; a reference to a secret is written as one.
    #[test]
    fn a_secret_the_server_keeps_is_left_alone_while_its_field_is_empty() {
        let schema = serde_json::json!({
            "type": "object",
            "definitions": { "SecretString": { "format": "password", "type": "string" } },
            "required": ["secret_access_key"],
            "properties": {
                "bucket": { "type": "string" },
                "secret_access_key": { "allOf": [{ "$ref": "#/definitions/SecretString" }] }
            }
        });
        let mut form = Form::of(&schema);
        let (bucket, secret) = (at(&form, "bucket"), at(&form, "secret_access_key"));
        form.fill(&serde_json::json!({ "kind": "s3", "bucket": "kept", "secret_access_key": "" }));
        form.kept(&["secret_access_key".to_string()]);
        assert!(form.field(secret).kept && !form.field(bucket).kept);
        // Left empty, it is an empty secret, which the server reads as "keep what you have";
        // and it is not a field left unfilled.
        assert_eq!(form.wrong(), None);
        assert_eq!(
            as_json(&form),
            serde_json::json!({ "bucket": "kept", "secret_access_key": "" })
        );

        assert!(form.takes_secret(secret) && !form.takes_secret(bucket));
        form.refer_to(secret, "r2-key");
        assert_eq!(
            form.written(secret).text().map(TextField::value),
            Some("secret://r2-key")
        );
        assert_eq!(
            as_json(&form),
            serde_json::json!({ "bucket": "kept", "secret_access_key": "secret://r2-key" })
        );
        // A reference is kept as masked as a credential, and goes on taking what is typed.
        form.take(secret, plain(KeyCode::Char('q')));
        assert_eq!(
            form.written(secret).text().map(|text| text.shown(40)),
            Some(("****************".to_string(), 16))
        );
    }

    /// What a configuration has is written into the fields of its name, a flag is turned as
    /// it says and a choice picks what it says.
    #[test]
    fn what_a_configuration_has_is_written_into_the_form() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "root_dir": { "type": "string" },
                "readonly": { "type": "boolean" },
                "size": { "type": ["integer", "null"] },
                "way": { "enum": ["auto", "fuse", "smb"] }
            }
        });
        let mut form = Form::of(&schema);
        let (root, size, on, way) = (
            at(&form, "root_dir"),
            at(&form, "size"),
            at(&form, "readonly"),
            at(&form, "way"),
        );
        form.fill(&serde_json::json!({
            "kind": "local",
            "root_dir": "/srv/files",
            "readonly": true,
            "size": 4194304,
            "way": "smb",
            "other": "not a field"
        }));
        let value = |at: usize| form.written(at).text().map(|text| text.value().to_string());
        assert_eq!(value(root).as_deref(), Some("/srv/files"));
        assert_eq!(value(size).as_deref(), Some("4194304"));
        assert_eq!(form.shown(on).as_deref(), Some("[x]"));
        assert_eq!(form.shown(way).as_deref(), Some("<smb>"));
        assert_eq!(
            as_json(&form),
            serde_json::json!({ "root_dir": "/srv/files", "readonly": true, "size": 4194304, "way": "smb" })
        );
    }
}
