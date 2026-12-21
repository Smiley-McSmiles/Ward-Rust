//! Clean XML DOM (`Element`, `Node`) backed by `quick-xml` plus a streaming
//! RFC 6120 open-tag / stanza frame reader.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use quick_xml::escape::{escape, partial_escape, resolve_predefined_entity};
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::NsReader;
use serde::{Deserialize, Serialize};

use crate::{Result, XmppError, NS_CLIENT};

const MAX_STREAM_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Lightweight XML DOM element for XMPP stanzas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Element {
    pub name: String,
    pub ns: String,
    pub attrs: BTreeMap<String, String>,
    pub children: Vec<Node>,
}

/// Child node inside an [`Element`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Node {
    Element(Element),
    Text(String),
}

impl Element {
    pub fn new(name: impl Into<String>, ns: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ns: ns.into(),
            attrs: BTreeMap::new(),
            children: Vec::new(),
        }
    }

    pub fn with_attr(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.attrs.insert(key.into(), val.into());
        self
    }

    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        let t = text.into();
        if !t.is_empty() {
            self.add_text(t);
        }
        self
    }

    pub fn with_child(mut self, child: Element) -> Self {
        self.children.push(Node::Element(child));
        self
    }

    pub fn attr(&self, key: &str) -> Option<&str> {
        self.attrs.get(key).map(|s| s.as_str())
    }

    pub fn set_attr(&mut self, key: impl Into<String>, val: impl Into<String>) -> &mut Self {
        self.attrs.insert(key.into(), val.into());
        self
    }

    pub fn remove_attr(&mut self, key: &str) -> Option<String> {
        self.attrs.remove(key)
    }

    /// Concatenated direct text content of this element.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for c in &self.children {
            if let Node::Text(t) = c {
                out.push_str(t);
            }
        }
        out
    }

    /// Direct text content if any `Node::Text` exists, else `None`.
    pub fn text_opt(&self) -> Option<String> {
        let mut has = false;
        let mut out = String::new();
        for c in &self.children {
            if let Node::Text(t) = c {
                has = true;
                out.push_str(t);
            }
        }
        if has { Some(out) } else { None }
    }

    pub fn set_text(&mut self, text: impl Into<String>) -> &mut Self {
        self.children.retain(|n| !matches!(n, Node::Text(_)));
        let t = text.into();
        if !t.is_empty() {
            self.children.push(Node::Text(t));
        }
        self
    }

    pub fn add_text(&mut self, text: impl Into<String>) -> &mut Self {
        let t = text.into();
        if t.is_empty() {
            return self;
        }
        if let Some(Node::Text(existing)) = self.children.last_mut() {
            existing.push_str(&t);
        } else {
            self.children.push(Node::Text(t));
        }
        self
    }

    /// Find the first direct child element matching `name` and `ns` (empty `ns` matches any).
    pub fn child(&self, name: &str, ns: &str) -> Option<&Element> {
        self.children.iter().find_map(|n| match n {
            Node::Element(e) if (name.is_empty() || e.name == name) && (ns.is_empty() || e.ns == ns) => Some(e),
            _ => None,
        })
    }

    /// Mutable lookup of the first direct child element matching `name` and `ns`.
    pub fn child_mut(&mut self, name: &str, ns: &str) -> Option<&mut Element> {
        self.children.iter_mut().find_map(|n| match n {
            Node::Element(e) if (name.is_empty() || e.name == name) && (ns.is_empty() || e.ns == ns) => Some(e),
            _ => None,
        })
    }

    /// Return all direct child elements matching `name` and `ns` (empty matches any).
    pub fn children(&self, name: &str, ns: &str) -> Vec<&Element> {
        self.children
            .iter()
            .filter_map(|n| match n {
                Node::Element(e)
                    if (name.is_empty() || e.name == name) && (ns.is_empty() || e.ns == ns) =>
                {
                    Some(e)
                }
                _ => None,
            })
            .collect()
    }

    /// Return all direct child elements regardless of name or namespace.
    pub fn all_children(&self) -> Vec<&Element> {
        self.children
            .iter()
            .filter_map(|n| match n {
                Node::Element(e) => Some(e),
                Node::Text(_) => None,
            })
            .collect()
    }

    pub fn add_child(&mut self, child: Element) -> &mut Element {
        self.children.push(Node::Element(child));
        match self.children.last_mut() {
            Some(Node::Element(e)) => e,
            _ => unreachable!(),
        }
    }

    pub fn remove_children(&mut self, name: &str, ns: &str) {
        self.children.retain(|n| match n {
            Node::Element(e) => !((name.is_empty() || e.name == name) && (ns.is_empty() || e.ns == ns)),
            Node::Text(_) => true,
        });
    }

    pub fn child_text(&self, name: &str, ns: &str) -> Option<String> {
        self.child(name, ns).map(|e| e.text())
    }

    /// Depth-first search for all descendant elements (excluding `self`) matching `name` and `ns`.
    pub fn find_descendants(&self, name: &str, ns: &str) -> Vec<&Element> {
        let mut out = Vec::new();
        self.collect_descendants(name, ns, &mut out);
        out
    }

    fn collect_descendants<'a>(&'a self, name: &str, ns: &str, out: &mut Vec<&'a Element>) {
        for c in self.all_children() {
            if (name.is_empty() || c.name == name) && (ns.is_empty() || c.ns == ns) {
                out.push(c);
            }
            c.collect_descendants(name, ns, out);
        }
    }

    /// Serialize this element to standalone XML (declares `xmlns` on root if non-empty).
    pub fn to_xml(&self) -> String {
        self.to_xml_with_parent_ns("")
    }

    /// Serialize this element as a stream stanza (omitting `xmlns` when it matches `parent_ns`, e.g. `jabber:client`).
    pub fn to_xml_with_parent_ns(&self, parent_ns: &str) -> String {
        let mut out = String::new();
        self.write_xml(&mut out, parent_ns);
        out
    }

    fn write_xml(&self, out: &mut String, parent_ns: &str) {
        out.push('<');
        out.push_str(&self.name);
        if !self.ns.is_empty() && self.ns != parent_ns {
            let _ = write!(out, " xmlns=\"{}\"", escape(&self.ns));
        } else if self.ns.is_empty() && !parent_ns.is_empty() {
            out.push_str(" xmlns=\"\"");
        }
        for (k, v) in &self.attrs {
            let _ = write!(out, " {}=\"{}\"", k, escape(v));
        }
        if self.children.is_empty() {
            out.push_str("/>");
            return;
        }
        out.push('>');
        let child_parent_ns = &self.ns;
        for child in &self.children {
            match child {
                Node::Text(t) => out.push_str(&partial_escape(t)),
                Node::Element(e) => e.write_xml(out, child_parent_ns),
            }
        }
        let _ = write!(out, "</{}>", self.name);
    }

    /// Parse a single XML element from a string.
    pub fn from_xml(xml: &str) -> Result<Self> {
        parse_element_with_stream_ns(xml, &[])
    }
}

/// Parse an XML string into an [`Element`], optionally inheriting namespace declarations
/// (`(prefix_or_empty, uri)`) from an enclosing `<stream:stream>` element.
pub(crate) fn parse_element_with_stream_ns(xml: &str, stream_ns: &[(String, String)]) -> Result<Element> {
    if stream_ns.is_empty() {
        parse_single_element(xml)
    } else {
        let mut wrapped = String::from("<__ward_stream_wrap");
        for (k, v) in stream_ns {
            if k.is_empty() {
                let _ = write!(wrapped, " xmlns=\"{}\"", escape(v));
            } else {
                let _ = write!(wrapped, " xmlns:{}=\"{}\"", k, escape(v));
            }
        }
        wrapped.push('>');
        wrapped.push_str(xml);
        wrapped.push_str("</__ward_stream_wrap>");
        let wrapper = parse_single_element(&wrapped)?;
        wrapper
            .children
            .into_iter()
            .find_map(|n| match n {
                Node::Element(e) => Some(e),
                Node::Text(_) => None,
            })
            .ok_or_else(|| XmppError::Xml("empty XML stanza".into()))
    }
}

fn parse_single_element(xml: &str) -> Result<Element> {
    let mut reader = NsReader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;

    loop {
        let (ns_res, event) = reader
            .read_resolved_event_into(&mut buf)
            .map_err(|e| XmppError::Xml(e.to_string()))?;

        match event {
            Event::Start(ref e) => {
                let elem = build_element(ns_res, e)?;
                stack.push(elem);
            }
            Event::Empty(ref e) => {
                let elem = build_element(ns_res, e)?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Node::Element(elem));
                } else {
                    root = Some(elem);
                    break;
                }
            }
            Event::End(_) => {
                let finished = stack
                    .pop()
                    .ok_or_else(|| XmppError::Xml("unexpected closing XML tag".into()))?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Node::Element(finished));
                } else {
                    root = Some(finished);
                    break;
                }
            }
            Event::Text(ref t) => {
                if let Some(cur) = stack.last_mut() {
                    cur.add_text(t.xml10_content().as_ref());
                }
            }
            Event::CData(ref c) => {
                if let Some(cur) = stack.last_mut() {
                    cur.add_text(c.xml10_content().as_ref());
                }
            }
            Event::GeneralRef(ref r) => {
                if let Some(cur) = stack.last_mut() {
                    let resolved = resolve_general_ref(r)?;
                    cur.add_text(resolved);
                }
            }
            Event::Decl(_) | Event::Comment(_) | Event::PI(_) | Event::DocType(_) => {}
            Event::Eof => break,
        }
        buf.clear();
    }

    if !stack.is_empty() {
        return Err(XmppError::Xml("unclosed XML element".into()));
    }
    root.ok_or_else(|| XmppError::Xml("no XML root element found".into()))
}

fn build_element(
    ns_res: ResolveResult<'_>,
    e: &quick_xml::events::BytesStart<'_>,
) -> Result<Element> {
    let name = e.local_name().as_ref().to_string();
    let ns = match ns_res {
        ResolveResult::Bound(ns) => ns.as_ref().to_string(),
        ResolveResult::Unbound => String::new(),
        ResolveResult::Unknown(prefix) => {
            return Err(XmppError::Xml(format!(
                "unbound XML namespace prefix: {prefix}"
            )));
        }
    };
    let mut attrs = BTreeMap::new();
    for attr_res in e.attributes() {
        let attr = attr_res.map_err(|err| XmppError::Xml(err.to_string()))?;
        let key = attr.key.as_ref();
        if key == "xmlns" || key.starts_with("xmlns:") {
            continue;
        }
        let val = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|err| XmppError::Xml(err.to_string()))?
            .into_owned();
        attrs.insert(key.to_string(), val);
    }
    Ok(Element {
        name,
        ns,
        attrs,
        children: Vec::new(),
    })
}

fn resolve_general_ref(r: &quick_xml::events::BytesRef<'_>) -> Result<String> {
    if let Some(ch) = r
        .resolve_char_ref()
        .map_err(|e| XmppError::Xml(e.to_string()))?
    {
        return Ok(ch.to_string());
    }
    let name = r.xml10_content();
    if let Some(val) = resolve_predefined_entity(name.as_ref()) {
        return Ok(val.to_string());
    }
    Err(XmppError::Xml(format!("unknown XML entity: &{};", name)))
}

/// Frames produced by [`StreamFramer`] from an RFC 6120 XMPP TCP/TLS byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamFrame {
    /// Opening `<stream:stream ...>` header received from the server.
    Open {
        id: Option<String>,
        from: Option<String>,
        to: Option<String>,
        version: Option<String>,
        ns_decls: Vec<(String, String)>,
    },
    /// Complete top-level child stanza / nonza inside `<stream:stream>`.
    Stanza(Element),
    /// Closing `</stream:stream>` received.
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FramerState {
    ExpectOpen,
    ReadingStanzas,
    Closed,
}

/// Incremental RFC 6120 XML stream framer that tolerates arbitrary TCP chunk splits,
/// whitespace keepalives, XML declarations, comments, CDATA, and stream restarts.
#[derive(Debug)]
pub struct StreamFramer {
    buf: Vec<u8>,
    state: FramerState,
    stream_ns: Vec<(String, String)>,
}

impl Default for StreamFramer {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamFramer {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(8192),
            state: FramerState::ExpectOpen,
            stream_ns: Vec::new(),
        }
    }

    /// Reset the framer after TLS upgrade or SASL stream restart (RFC 6120 §4.3.3).
    pub fn reset(&mut self) {
        self.buf.clear();
        self.state = FramerState::ExpectOpen;
        self.stream_ns.clear();
    }

    /// Push newly read bytes into the framer buffer.
    pub fn push_bytes(&mut self, data: &[u8]) -> Result<()> {
        if self.buf.len() + data.len() > MAX_STREAM_BUFFER_BYTES {
            return Err(XmppError::Stream("XML stream buffer exceeded 8 MiB limit".into()));
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    /// Pop the next complete [`StreamFrame`], or `Ok(None)` if more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<StreamFrame>> {
        if self.state == FramerState::Closed {
            return Ok(None);
        }

        loop {
            let trimmed_start = skip_ws_bom(&self.buf);
            if trimmed_start > 0 {
                self.buf.drain(..trimmed_start);
            }
            if self.buf.is_empty() {
                return Ok(None);
            }

            // Skip XML declarations <?...?> and comments <!-- ... -->
            if self.buf.starts_with(b"<?") {
                if let Some(end) = find_bytes(&self.buf, b"?>") {
                    self.buf.drain(..end + 2);
                    continue;
                }
                return Ok(None);
            }
            if self.buf.starts_with(b"<!--") {
                if let Some(end) = find_bytes(&self.buf, b"-->") {
                    self.buf.drain(..end + 3);
                    continue;
                }
                return Ok(None);
            }

            if self.buf[0] != b'<' {
                return Err(XmppError::Xml("unexpected character data outside XMPP stanza".into()));
            }

            match self.state {
                FramerState::ExpectOpen => {
                    let Some((tag_end, self_closing)) = find_open_tag_end(&self.buf) else {
                        return Ok(None);
                    };
                    let tag_bytes = self.buf[..=tag_end].to_vec();
                    let tag_str = std::str::from_utf8(&tag_bytes)
                        .map_err(|e| XmppError::Xml(e.to_string()))?;

                    let open_frame = parse_stream_open_tag(tag_str, self_closing)?;
                    self.buf.drain(..=tag_end);
                    if let StreamFrame::Open { ref ns_decls, .. } = open_frame {
                        self.stream_ns = ns_decls.clone();
                    }
                    self.state = if self_closing {
                        FramerState::Closed
                    } else {
                        FramerState::ReadingStanzas
                    };
                    return Ok(Some(open_frame));
                }
                FramerState::ReadingStanzas => {
                    if self.buf.starts_with(b"</") {
                        let Some(end) = find_tag_gt(&self.buf) else {
                            return Ok(None);
                        };
                        self.buf.drain(..=end);
                        self.state = FramerState::Closed;
                        return Ok(Some(StreamFrame::Close));
                    }

                    let Some(end_idx) = find_complete_element_end(&self.buf)? else {
                        return Ok(None);
                    };
                    let stanza_bytes = self.buf[..=end_idx].to_vec();
                    let stanza_str = std::str::from_utf8(&stanza_bytes)
                        .map_err(|e| XmppError::Xml(e.to_string()))?;
                    let elem = parse_element_with_stream_ns(stanza_str, &self.stream_ns)?;
                    self.buf.drain(..=end_idx);
                    return Ok(Some(StreamFrame::Stanza(elem)));
                }
                FramerState::Closed => return Ok(None),
            }
        }
    }
}

fn parse_stream_open_tag(tag_str: &str, self_closing: bool) -> Result<StreamFrame> {
    let synthetic = if self_closing {
        tag_str.to_string()
    } else if let Some(prefix) = tag_str.strip_suffix('>') {
        format!("{prefix}/>")
    } else {
        return Err(XmppError::Xml("malformed stream open tag".into()));
    };

    let mut reader = quick_xml::Reader::from_str(&synthetic);
    let mut buf = Vec::new();
    let event = reader
        .read_event_into(&mut buf)
        .map_err(|e| XmppError::Xml(e.to_string()))?;

    let start = match event {
        Event::Empty(e) | Event::Start(e) => e,
        _ => return Err(XmppError::Xml("expected <stream:stream> open tag".into())),
    };

    let local = start.local_name();
    let local = local.as_ref();
    if local != "stream" {
        return Err(XmppError::Xml(format!("expected <stream:stream>, got <{local}>")));
    }

    let mut id = None;
    let mut from = None;
    let mut to = None;
    let mut version = None;
    let mut ns_decls = Vec::new();

    for attr_res in start.attributes() {
        let attr = attr_res.map_err(|e| XmppError::Xml(e.to_string()))?;
        let key = attr.key.as_ref();
        let val = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|e| XmppError::Xml(e.to_string()))?
            .into_owned();
        if key == "xmlns" {
            ns_decls.push((String::new(), val));
        } else if let Some(prefix) = key.strip_prefix("xmlns:") {
            ns_decls.push((prefix.to_string(), val));
        } else if key == "id" {
            id = Some(val);
        } else if key == "from" {
            from = Some(val);
        } else if key == "to" {
            to = Some(val);
        } else if key == "version" {
            version = Some(val);
        }
    }

    if !ns_decls.iter().any(|(p, _)| p.is_empty()) {
        ns_decls.push((String::new(), NS_CLIENT.to_string()));
    }

    Ok(StreamFrame::Open {
        id,
        from,
        to,
        version,
        ns_decls,
    })
}

fn skip_ws_bom(buf: &[u8]) -> usize {
    let mut i = 0;
    if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
        i = 3;
    }
    while i < buf.len() && buf[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_tag_gt(buf: &[u8]) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &b) in buf.iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'\'' || b == b'"' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
    }
    None
}

fn find_open_tag_end(buf: &[u8]) -> Option<(usize, bool)> {
    let gt = find_tag_gt(buf)?;
    let mut j = gt;
    while j > 0 && buf[j - 1].is_ascii_whitespace() {
        j -= 1;
    }
    let self_closing = j > 0 && buf[j - 1] == b'/';
    Some((gt, self_closing))
}

fn find_complete_element_end(buf: &[u8]) -> Result<Option<usize>> {
    let mut i = 0;
    let mut depth: usize = 0;

    while i < buf.len() {
        if buf[i] != b'<' {
            i += 1;
            continue;
        }
        let tail = &buf[i..];
        if tail.starts_with(b"<!--") {
            let Some(rel) = find_bytes(&buf[i + 4..], b"-->") else {
                return Ok(None);
            };
            i += 4 + rel + 3;
            continue;
        }
        if tail.starts_with(b"<![CDATA[") {
            let Some(rel) = find_bytes(&buf[i + 9..], b"]]>") else {
                return Ok(None);
            };
            i += 9 + rel + 3;
            continue;
        }
        if tail.starts_with(b"<?") {
            let Some(rel) = find_bytes(&buf[i + 2..], b"?>") else {
                return Ok(None);
            };
            i += 2 + rel + 2;
            continue;
        }
        if tail.starts_with(b"<!") {
            if b"<!--".starts_with(tail) || b"<![CDATA[".starts_with(tail) {
                return Ok(None);
            }
            return Err(XmppError::Stream(
                "restricted XML (DOCTYPE/ENTITY forbidden by RFC 6120 §11.1)".into(),
            ));
        }
        if buf[i..].starts_with(b"</") {
            let Some(rel_gt) = find_tag_gt(&buf[i..]) else {
                return Ok(None);
            };
            if depth == 0 {
                return Err(XmppError::Xml("unexpected closing tag".into()));
            }
            depth -= 1;
            let tag_end = i + rel_gt;
            if depth == 0 {
                return Ok(Some(tag_end));
            }
            i = tag_end + 1;
            continue;
        }

        // Regular start or self-closing tag
        let Some((rel_gt, self_closing)) = find_open_tag_end(&buf[i..]) else {
            return Ok(None);
        };
        let tag_end = i + rel_gt;
        if !self_closing {
            depth += 1;
        } else if depth == 0 {
            return Ok(Some(tag_end));
        }
        i = tag_end + 1;
    }

    Ok(None)
}
