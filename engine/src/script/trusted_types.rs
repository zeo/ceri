// trusted types: strings that a policy of the page has passed as fit for a place that makes markup
// or script of them. every such place takes them for their text

use super::object::{JsObject, ObjectClass, ObjectHandle, new_object};
use super::operations::{is_callable, is_primitive};
use super::realm::{Builder, Native};
use super::*;

const FACTORY: &str = "TrustedTypePolicyFactory";
const POLICY: &str = "TrustedTypePolicy";

#[derive(Clone, Copy, Debug)]
pub(super) enum TrustedMember {
    CreatePolicy,
    Is(&'static str),
    AttributeType,
    PropertyType,
    // a policy's method and the type it makes
    Create(&'static str, &'static str),
    Text(&'static str),
}

const TYPES: [(&str, &str); 3] = [
    ("createHTML", "TrustedHTML"),
    ("createScript", "TrustedScript"),
    ("createScriptURL", "TrustedScriptURL"),
];

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    hosts: &mut HashMap<&'static str, ObjectHandle>,
    globals: &mut Vec<(&'static str, Value)>,
) {
    use TrustedMember::{AttributeType, Create, CreatePolicy, Is, PropertyType, Text};
    for name in [
        FACTORY,
        POLICY,
        "TrustedHTML",
        "TrustedScript",
        "TrustedScriptURL",
    ] {
        let prototype = new_object(JsObject::with_prototype(
            Some(object_prototype.clone()),
            ObjectClass::Ordinary,
        ));
        let methods: &[(&str, TrustedMember, u32)] = match name {
            FACTORY => &[
                ("createPolicy", CreatePolicy, 1),
                ("isHTML", Is("TrustedHTML"), 1),
                ("isScript", Is("TrustedScript"), 1),
                ("isScriptURL", Is("TrustedScriptURL"), 1),
                ("getAttributeType", AttributeType, 2),
                ("getPropertyType", PropertyType, 2),
            ],
            POLICY => &TYPES.map(|(method, made)| (method, Create(method, made), 1)),
            made => &["toString", "toJSON"].map(|method| (method, Text(made), 0)),
        };
        for &(method, member, length) in methods {
            build.method(&prototype, method, Native::Trusted(member), length);
        }
        let attributes: &[&str] = match name {
            FACTORY => &["emptyHTML", "emptyScript", "defaultPolicy"],
            POLICY => &["name"],
            _ => &[],
        };
        super::records::define_attributes(build, &prototype, name, attributes);
        build.value(
            &prototype,
            symbol_key!(toStringTag),
            Value::String(name.into()),
        );
        let constructor = build.constructor(Native::IllegalConstructor, name, 0, &prototype);
        globals.push((name, Value::Object(constructor)));
        hosts.insert(name, prototype);
    }
    let empty = |made: &'static str| {
        super::records::new_record(made, &hosts[made], [("text", Value::String("".into()))])
    };
    let factory = super::records::new_record(
        FACTORY,
        &hosts[FACTORY],
        [
            ("emptyHTML", empty("TrustedHTML")),
            ("emptyScript", empty("TrustedScript")),
            ("defaultPolicy", Value::Null),
            ("names", Value::String("".into())),
        ],
    );
    globals.push(("trustedTypes", factory));
}

// the type a place that makes script takes, by the element and the attribute or property
fn sink_type(tag: &str, name: &str, attribute: bool) -> Option<&'static str> {
    Some(match (tag, name) {
        ("script", "src") => "TrustedScriptURL",
        ("script", "text" | "textContent" | "innerText") if !attribute => "TrustedScript",
        ("iframe", "srcdoc") => "TrustedHTML",
        (_, "innerHTML" | "outerHTML") if !attribute => "TrustedHTML",
        (_, name) if attribute && super::interfaces::is_element_handler(name) => "TrustedScript",
        _ => return None,
    })
}

impl ScriptRuntime {
    // the text of a trusted type, for the places that only take strings
    pub(super) fn trusted_text(value: &Value, made: &str) -> Option<JsStr> {
        match super::records::field_of(value, made, "text")? {
            Value::String(text) => Some(text),
            _ => None,
        }
    }

    pub(super) fn call_trusted(
        &mut self,
        member: TrustedMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let (interface, method, needs) = match member {
            TrustedMember::CreatePolicy => (FACTORY, "createPolicy", 1),
            TrustedMember::Is("TrustedHTML") => (FACTORY, "isHTML", 1),
            TrustedMember::Is("TrustedScript") => (FACTORY, "isScript", 1),
            TrustedMember::Is(_) => (FACTORY, "isScriptURL", 1),
            TrustedMember::AttributeType => (FACTORY, "getAttributeType", 2),
            TrustedMember::PropertyType => (FACTORY, "getPropertyType", 2),
            TrustedMember::Create(method, _) => (POLICY, method, 1),
            TrustedMember::Text(made) => (made, "toString", 0),
        };
        if !Self::is_record(this, interface) {
            return Err(self.type_error("Illegal invocation"));
        }
        let failed = format!("Failed to execute '{method}' on '{interface}'");
        if arguments.len() < needs {
            return Err(self.too_few_arguments(&failed, needs, arguments.len()));
        }
        match member {
            TrustedMember::Text(made) => {
                Ok(Self::trusted_text(this, made).map_or(Value::Undefined, Value::String))
            }
            TrustedMember::Is(made) => Ok(Value::Bool(Self::is_record(&arguments[0], made))),
            TrustedMember::AttributeType | TrustedMember::PropertyType => {
                let attribute = matches!(member, TrustedMember::AttributeType);
                let tag = self
                    .coerce_string(arguments[0].clone())?
                    .to_ascii_lowercase();
                let mut name = self.coerce_string(arguments[1].clone())?;
                if attribute {
                    name.make_ascii_lowercase();
                }
                Ok(sink_type(&tag, &name, attribute)
                    .map_or(Value::Null, |made| Value::String(made.into())))
            }
            TrustedMember::CreatePolicy => self.create_policy(this, arguments, &failed),
            TrustedMember::Create(method, made) => {
                let callback = super::records::field_of(this, POLICY, method);
                let Some(callback) = callback.filter(is_callable) else {
                    let name = super::records::field_of(this, POLICY, "name");
                    let name = name.map(|name| name.string_value()).unwrap_or_default();
                    return Err(self.type_error(format!(
                        "{failed}: Policy {name}'s TrustedTypePolicyOptions did not specify a '{method}' member."
                    )));
                };
                let mut given = arguments.to_vec();
                given[0] = Value::String(self.coerce_js_str(given[0].clone())?);
                let text = match self.call_function(callback, Value::Undefined, given)? {
                    Value::Null | Value::Undefined => JsStr::default(),
                    text => self.coerce_js_str(text)?,
                };
                Ok(self.host_record(made, [("text", Value::String(text))]))
            }
        }
    }

    fn create_policy(
        &mut self,
        factory: &Value,
        arguments: &[Value],
        failed: &str,
    ) -> Result<Value, ScriptError> {
        let name = self.coerce_string(arguments[0].clone())?;
        let options = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        if is_primitive(&options) && !matches!(options, Value::Undefined | Value::Null) {
            return Err(self.type_error(format!(
                "{failed}: The provided value is not of type 'TrustedTypePolicyOptions'."
            )));
        }
        let mut fields = vec![("name", Value::String(name.as_str().into()))];
        for (method, _) in TYPES {
            if is_primitive(&options) {
                break;
            }
            let callback = self.get_property(&options, method)?;
            if matches!(callback, Value::Undefined) {
                continue;
            }
            if !is_callable(&callback) {
                return Err(self.type_error(format!(
                    "{failed}: Failed to read the '{method}' property from 'TrustedTypePolicyOptions': The provided value is not a function."
                )));
            }
            fields.push((method, callback));
        }
        // names are kept one a line, and no line of theirs has a break in it
        let names = super::records::field_of(factory, FACTORY, "names")
            .map(|names| names.string_value())
            .unwrap_or_default();
        let line = name.replace('\n', " ");
        let taken = names.lines().any(|held| held == line);
        let policies = self.content_security_policy();
        if let Err(directive) = policies.trusted_policy(&name, taken) {
            self.report(format!(
                "Refused to create a TrustedTypePolicy named '{name}' because it violates the following Content Security Policy directive: \"{directive}\"."
            ));
            return Err(self.type_error(format!(
                "{failed}: Policy \"{name}\" {}.",
                if taken {
                    "already exists"
                } else {
                    "disallowed"
                }
            )));
        }
        if taken && name == "default" {
            return Err(self.type_error(format!(
                "{failed}: Policy with name \"default\" already exists."
            )));
        }
        let policy = self.host_record(POLICY, fields);
        super::records::set_field(
            factory,
            "names",
            Value::String(format!("{names}{line}\n").into()),
        );
        if name == "default" {
            super::records::set_field(factory, "defaultPolicy", policy.clone());
        }
        Ok(policy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn says(source: &str) -> String {
        let document = crate::dom::Document::parse("<div id=host></div>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .eval_script_value(&format!(
                "const fails = (run) => {{ try {{ return run() }} catch (e) {{ return e.name }} }}; [{source}].join('|')"
            ))
            .unwrap()
            .string_value()
    }

    #[test]
    fn a_policy_makes_strings_that_markup_and_eval_take() {
        assert_eq!(
            says(
                r#"
                (globalThis.p = trustedTypes.createPolicy("p", {
                    createHTML: (text, more) => text.toUpperCase() + (more ?? ""),
                    createScript: (text) => text,
                })) instanceof TrustedTypePolicy,
                p.name, (globalThis.h = p.createHTML("<b>x</b>", 5)) instanceof TrustedHTML,
                h, JSON.stringify(h), (host.innerHTML = h, host.innerHTML),
                trustedTypes.isHTML(h), trustedTypes.isScript(h), trustedTypes.isHTML("x"),
                eval(p.createScript("2 + 3")), fails(() => p.createScriptURL("x")),
                fails(() => new TrustedHTML()), trustedTypes.emptyHTML + "."
                "#
            ),
            "true|p|true|<B>X</B>5|\"<B>X</B>5\"|<b>X</b>5|true|false|false|5|TypeError|TypeError|."
        );
    }

    #[test]
    fn one_policy_is_the_default_and_sinks_name_their_types() {
        assert_eq!(
            says(
                r#"
                trustedTypes.defaultPolicy, trustedTypes.createPolicy("a").name,
                trustedTypes.createPolicy("a").name,
                (globalThis.d = trustedTypes.createPolicy("default", {})) === trustedTypes.defaultPolicy,
                fails(() => trustedTypes.createPolicy("default", {})),
                fails(() => trustedTypes.createPolicy()),
                fails(() => trustedTypes.createPolicy("x", 5)),
                fails(() => trustedTypes.createPolicy("x", { createHTML: 5 })),
                trustedTypes.getAttributeType("SCRIPT", "src"),
                trustedTypes.getAttributeType("div", "onclick"),
                trustedTypes.getAttributeType("div", "title"),
                trustedTypes.getPropertyType("div", "innerHTML")
                "#
            ),
            "|a|a|true|TypeError|TypeError|TypeError|TypeError|TrustedScriptURL|TrustedScript||TrustedHTML"
        );
    }

    #[test]
    fn a_policy_of_the_document_says_which_names_there_may_be() {
        let mut policies = crate::csp::Policies::default();
        policies.add("trusted-types one two");
        assert!(policies.trusted_policy("one", false).is_ok());
        assert!(policies.trusted_policy("one", true).is_err());
        assert!(policies.trusted_policy("three", false).is_err());
        let mut policies = crate::csp::Policies::default();
        policies.add("trusted-types * 'allow-duplicates'");
        assert!(policies.trusted_policy("three", true).is_ok());
        assert!(
            crate::csp::Policies::default()
                .trusted_policy("x", true)
                .is_ok()
        );
    }
}
