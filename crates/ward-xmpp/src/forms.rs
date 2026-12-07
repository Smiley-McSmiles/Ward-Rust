//! XEP-0004 Data Forms parser and serializer, including XEP-0221 Media Element
//! and XEP-0231 Bits of Binary (CAPTCHA) resolution.

use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};

use crate::xml::{Element, Node};

pub const NS_DATA_FORMS: &str = "jabber:x:data";
pub const NS_MEDIA: &str = "urn:xmpp:media-element";
pub const NS_BOB: &str = "urn:xmpp:bob";
pub const NS_VALIDATE: &str = "http://jabber.org/protocol/xdata-validate";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FieldType {
    Boolean,
    Fixed,
    Hidden,
    JidMulti,
    JidSingle,
    ListMulti,
    ListSingle,
    TextMulti,
    TextPrivate,
    #[default]
    TextSingle,
}

impl FieldType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Boolean => "boolean",
            Self::Fixed => "fixed",
            Self::Hidden => "hidden",
            Self::JidMulti => "jid-multi",
            Self::JidSingle => "jid-single",
            Self::ListMulti => "list-multi",
            Self::ListSingle => "list-single",
            Self::TextMulti => "text-multi",
            Self::TextPrivate => "text-private",
            Self::TextSingle => "text-single",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "boolean" => Self::Boolean,
            "fixed" => Self::Fixed,
            "hidden" => Self::Hidden,
            "jid-multi" => Self::JidMulti,
            "jid-single" => Self::JidSingle,
            "list-multi" => Self::ListMulti,
            "list-single" => Self::ListSingle,
            "text-multi" => Self::TextMulti,
            "text-private" => Self::TextPrivate,
            _ => Self::TextSingle,
        }
    }

    pub fn is_multi(self) -> bool {
        matches!(self, Self::JidMulti | Self::ListMulti | Self::TextMulti)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormKind {
    #[default]
    Form,
    Submit,
    Cancel,
    Result,
}

impl FormKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Form => "form",
            Self::Submit => "submit",
            Self::Cancel => "cancel",
            Self::Result => "result",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "submit" => Self::Submit,
            "cancel" => Self::Cancel,
            "result" => Self::Result,
            _ => Self::Form,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub mime: String,
    pub uri: String,
    pub data: Option<Vec<u8>>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub var: String,
    pub field_type: FieldType,
    pub label: String,
    pub desc: String,
    pub required: bool,
    pub values: Vec<String>,
    pub options: Vec<(String, String)>, // (value, label)
    pub media: Vec<Media>,
    pub open_list: bool,
}

impl Default for Field {
    fn default() -> Self {
        Self {
            var: String::new(),
            field_type: FieldType::TextSingle,
            label: String::new(),
            desc: String::new(),
            required: false,
            values: Vec::new(),
            options: Vec::new(),
            media: Vec::new(),
            open_list: false,
        }
    }
}

impl Field {
    pub fn new(var: impl Into<String>, field_type: FieldType) -> Self {
        Self {
            var: var.into(),
            field_type,
            ..Default::default()
        }
    }

    pub fn value(&self) -> &str {
        self.values.first().map(|s| s.as_str()).unwrap_or("")
    }

    pub fn set_value(&mut self, v: impl Into<String>) {
        let s = v.into();
        if s.is_empty() {
            self.values.clear();
        } else {
            self.values = vec![s];
        }
    }

    pub fn bool_value(&self) -> bool {
        matches!(self.value().to_ascii_lowercase().as_str(), "1" | "true")
    }

    pub fn is_multi(&self) -> bool {
        self.field_type.is_multi()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DataForm {
    pub kind: FormKind,
    pub title: String,
    pub instructions: Vec<String>,
    pub fields: Vec<Field>,
    pub reported: Vec<Field>,
    pub items: Vec<BTreeMap<String, Vec<String>>>,
}

impl DataForm {
    pub fn new(kind: FormKind) -> Self {
        Self {
            kind,
            ..Default::default()
        }
    }

    pub fn form_type(&self) -> &str {
        self.get("FORM_TYPE").map(|f| f.value()).unwrap_or("")
    }

    pub fn get(&self, var: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.var == var)
    }

    pub fn get_mut(&mut self, var: &str) -> Option<&mut Field> {
        self.fields.iter_mut().find(|f| f.var == var)
    }

    pub fn value(&self, var: &str) -> &str {
        self.get(var).map(|f| f.value()).unwrap_or("")
    }

    pub fn values(&self, var: &str) -> &[String] {
        self.get(var).map(|f| f.values.as_slice()).unwrap_or(&[])
    }

    pub fn set(&mut self, var: &str, value: impl Into<String>) {
        let val = value.into();
        if let Some(f) = self.get_mut(var) {
            f.set_value(val);
        } else {
            let mut f = Field::new(var, FieldType::TextSingle);
            f.set_value(val);
            self.fields.push(f);
        }
    }

    pub fn set_values(&mut self, var: &str, values: Vec<String>) {
        if let Some(f) = self.get_mut(var) {
            f.values = values;
        } else {
            let mut f = Field::new(var, FieldType::ListMulti);
            f.values = values;
            self.fields.push(f);
        }
    }

    pub fn set_bool(&mut self, var: &str, val: bool) {
        let s = if val { "1" } else { "0" };
        if let Some(f) = self.get_mut(var) {
            f.values = vec![s.to_string()];
        } else {
            let mut f = Field::new(var, FieldType::Boolean);
            f.values = vec![s.to_string()];
            self.fields.push(f);
        }
    }

    pub fn missing_required(&self) -> Vec<&Field> {
        self.fields
            .iter()
            .filter(|f| {
                f.required
                    && !matches!(
                        f.field_type,
                        FieldType::Fixed | FieldType::Hidden | FieldType::Boolean
                    )
                    && !f.values.iter().any(|v| !v.trim().is_empty())
            })
            .collect()
    }
}

/// Extract XEP-0231 Bits of Binary `<data xmlns='urn:xmpp:bob'/>` payloads from a stanza.
pub fn bob_data(stanza: &Element) -> BTreeMap<String, (String, Vec<u8>)> {
    let mut out = BTreeMap::new();
    for d in stanza.find_descendants("data", NS_BOB) {
        let cid = d.attr("cid").unwrap_or("").to_string();
        let mime = d.attr("type").unwrap_or("").to_string();
        let raw_b64 = d.text();
        let cleaned: String = raw_b64.split_whitespace().collect();
        if let Ok(decoded) = BASE64.decode(cleaned.as_bytes()) {
            out.insert(cid, (mime, decoded));
        }
    }
    out
}

/// Parse an `<x xmlns='jabber:x:data'/>` element. Pass `stanza` to resolve `cid:` CAPTCHA media.
pub fn parse(el: &Element, stanza: Option<&Element>) -> DataForm {
    let bob = stanza.map(bob_data).unwrap_or_default();
    let mut form = DataForm {
        kind: FormKind::from_str_lossy(el.attr("type").unwrap_or("form")),
        title: el.child_text("title", NS_DATA_FORMS).unwrap_or_default(),
        instructions: el
            .children("instructions", NS_DATA_FORMS)
            .into_iter()
            .map(|i| i.text())
            .filter(|t| !t.is_empty())
            .collect(),
        fields: Vec::new(),
        reported: Vec::new(),
        items: Vec::new(),
    };

    for f in el.children("field", NS_DATA_FORMS) {
        form.fields.push(parse_field(f, &bob));
    }

    if let Some(rep) = el.child("reported", NS_DATA_FORMS) {
        for f in rep.children("field", NS_DATA_FORMS) {
            form.reported.push(parse_field(f, &bob));
        }
    }

    for item in el.children("item", NS_DATA_FORMS) {
        let mut row = BTreeMap::new();
        for f in item.children("field", NS_DATA_FORMS) {
            let var = f.attr("var").unwrap_or("").to_string();
            let vals = f
                .children("value", NS_DATA_FORMS)
                .into_iter()
                .map(|v| v.text())
                .collect();
            row.insert(var, vals);
        }
        form.items.push(row);
    }

    form
}

fn parse_field(el: &Element, bob: &BTreeMap<String, (String, Vec<u8>)>) -> Field {
    let mut f = Field {
        var: el.attr("var").unwrap_or("").to_string(),
        field_type: FieldType::from_str_lossy(el.attr("type").unwrap_or("text-single")),
        label: el.attr("label").unwrap_or("").to_string(),
        desc: el.child_text("desc", NS_DATA_FORMS).unwrap_or_default(),
        required: el.child("required", NS_DATA_FORMS).is_some(),
        values: el
            .children("value", NS_DATA_FORMS)
            .into_iter()
            .map(|v| v.text())
            .collect(),
        options: Vec::new(),
        media: Vec::new(),
        open_list: false,
    };

    for opt in el.children("option", NS_DATA_FORMS) {
        let val = opt.child_text("value", NS_DATA_FORMS).unwrap_or_default();
        let label = opt.attr("label").unwrap_or(&val).to_string();
        f.options.push((val, label));
    }

    if let Some(validate) = el.child("validate", NS_VALIDATE)
        && validate.child("open", NS_VALIDATE).is_some() {
            f.open_list = true;
        }

    if let Some(media) = el.child("media", NS_MEDIA) {
        let width = media
            .attr("width")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let height = media
            .attr("height")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        for u in media.children("uri", NS_MEDIA) {
            let uri = u.text().trim().to_string();
            let data = uri
                .strip_prefix("cid:")
                .and_then(|cid| bob.get(cid))
                .map(|(_, bytes)| bytes.clone());
            f.media.push(Media {
                mime: u.attr("type").unwrap_or("").to_string(),
                uri,
                data,
                width,
                height,
            });
        }
    }

    f
}

/// Find and parse the first `<x xmlns='jabber:x:data'/>` child of `parent`.
pub fn find(parent: &Element, stanza: Option<&Element>) -> Option<DataForm> {
    parent
        .child("x", NS_DATA_FORMS)
        .map(|el| parse(el, stanza))
}

/// Serialize a [`DataForm`] into an `<x xmlns='jabber:x:data'/>` element.
pub fn to_element(form: &DataForm, kind: FormKind, include_all: bool) -> Element {
    let mut x = Element::new("x", NS_DATA_FORMS).with_attr("type", kind.as_str());
    if matches!(kind, FormKind::Form | FormKind::Result) {
        if !form.title.is_empty() {
            x.add_child(Element::new("title", NS_DATA_FORMS).with_text(&form.title));
        }
        for instr in &form.instructions {
            x.add_child(Element::new("instructions", NS_DATA_FORMS).with_text(instr));
        }
    }
    if kind == FormKind::Cancel {
        return x;
    }

    for f in &form.fields {
        if kind == FormKind::Submit && (f.field_type == FieldType::Fixed || f.var.is_empty()) {
            continue;
        }
        let mut fe = Element::new("field", NS_DATA_FORMS);
        if !f.var.is_empty() {
            fe.set_attr("var", &f.var);
        }
        if kind != FormKind::Submit || include_all || f.var == "FORM_TYPE" {
            if f.field_type != FieldType::TextSingle || kind != FormKind::Submit {
                fe.set_attr("type", f.field_type.as_str());
            }
            if !f.label.is_empty() && kind != FormKind::Submit {
                fe.set_attr("label", &f.label);
            }
        }
        let values: Vec<String> = if f.field_type == FieldType::Boolean && !f.values.is_empty() {
            vec![if f.bool_value() {
                "1".to_string()
            } else {
                "0".to_string()
            }]
        } else {
            f.values.clone()
        };
        for v in values {
            fe.add_child(Element::new("value", NS_DATA_FORMS).with_text(v));
        }
        if kind != FormKind::Submit {
            for (val, label) in &f.options {
                let mut opt = Element::new("option", NS_DATA_FORMS);
                if !label.is_empty() {
                    opt.set_attr("label", label);
                }
                opt.add_child(Element::new("value", NS_DATA_FORMS).with_text(val));
                fe.add_child(opt);
            }
        }
        x.children.push(Node::Element(fe));
    }

    x
}

/// Build a compact submit form (e.g. for PEP publish-options or MAM queries).
pub fn simple(form_type: &str, values: &[(&str, Vec<String>)], kind: FormKind) -> Element {
    let mut form = DataForm::new(kind);
    form.fields.push(Field {
        var: "FORM_TYPE".to_string(),
        field_type: FieldType::Hidden,
        values: vec![form_type.to_string()],
        ..Default::default()
    });
    for (k, vs) in values {
        form.fields.push(Field {
            var: (*k).to_string(),
            field_type: FieldType::TextSingle,
            values: vs.clone(),
            ..Default::default()
        });
    }
    to_element(&form, kind, false)
}
