//! Pure-Rust HTML parser and XPath subset evaluator backed by `scraper` (`html5ever`).
//! Used when the `portable` feature is enabled without `libxml2-html`, eliminating the
//! vendored C libxml2 + CMake cross-compilation requirement on Windows/Android.

use scraper::node::Node as ScraperNode;
use scraper::{ElementRef, Html};

use crate::{Result, WebSearchError};

pub(crate) struct Document {
    html: Html,
}

#[derive(Clone, Copy)]
pub(crate) struct Node<'d> {
    element: ElementRef<'d>,
}

#[derive(Clone)]
pub(crate) enum XItem<'d> {
    Node(Node<'d>),
    Text(String),
}

#[allow(dead_code)]
pub(crate) enum XValue<'d> {
    Nodes(Vec<XItem<'d>>),
    Bool(bool),
    Num(f64),
    Str(String),
}

impl Document {
    pub(crate) fn fromstring(html_text: &str) -> Result<Self> {
        if html_text.trim().is_empty() {
            return Err(WebSearchError::Parse("empty HTML document".to_owned()));
        }
        let html = Html::parse_document(html_text);
        Ok(Self { html })
    }

    pub(crate) fn root(&self) -> Node<'_> {
        Node {
            element: self.html.root_element(),
        }
    }
}

impl<'d> Node<'d> {
    #[allow(dead_code)]
    pub(crate) fn content(&self) -> String {
        self.element.text().collect::<Vec<_>>().concat()
    }

    #[allow(dead_code)]
    pub(crate) fn attr(&self, name: &str) -> Option<String> {
        self.element.value().attr(name).map(|s| s.to_owned())
    }

    pub(crate) fn xpath(&self, expr: &str) -> Result<XValue<'d>> {
        let mut combined: Vec<XItem<'d>> = Vec::new();
        for branch in split_top_level(expr, '|') {
            let b = branch.trim();
            if b.is_empty() {
                continue;
            }
            combined.extend(eval_path(self.element, b)?);
        }
        Ok(XValue::Nodes(combined))
    }

    pub(crate) fn xpath_nodes(&self, expr: &str) -> Result<Vec<Node<'d>>> {
        match self.xpath(expr)? {
            XValue::Nodes(items) => Ok(items
                .into_iter()
                .filter_map(|i| match i {
                    XItem::Node(n) => Some(n),
                    XItem::Text(_) => None,
                })
                .collect()),
            _ => Ok(Vec::new()),
        }
    }

    pub(crate) fn xpath_strings(&self, expr: &str) -> Result<Vec<String>> {
        match self.xpath(expr)? {
            XValue::Nodes(items) => items
                .into_iter()
                .map(|i| match i {
                    XItem::Text(t) => Ok(t),
                    XItem::Node(_) => Err(WebSearchError::Internal(
                        "sequence item 0: expected str instance, element found".to_owned(),
                    )),
                })
                .collect(),
            XValue::Str(s) => Ok(vec![s]),
            _ => Err(WebSearchError::Internal(
                "can only join an iterable of str".to_owned(),
            )),
        }
    }

    pub(crate) fn xpath_joined(&self, expr: &str) -> Result<String> {
        let joined = self.xpath_strings(expr)?.concat();
        Ok(crate::normalize::collapse_whitespace(&joined))
    }
}

pub(crate) fn extract_results(
    html_text: &str,
    items_xpath: &str,
    elements: &[(&'static str, &str)],
) -> Result<Vec<Vec<(&'static str, String)>>> {
    let document = Document::fromstring(html_text)?;
    let tree = document.root();
    let mut results = Vec::new();
    for item in tree.xpath_nodes(items_xpath)? {
        let mut fields = Vec::with_capacity(elements.len());
        for (key, expr) in elements {
            fields.push((*key, item.xpath_joined(expr)?));
        }
        results.push(fields);
    }
    Ok(results)
}

#[derive(Debug)]
#[allow(dead_code)]
enum Axis {
    Child,
    Descendant,
    SelfOnly,
}

#[derive(Debug)]
struct Step {
    axis: Axis,
    target: String,
    predicates: Vec<String>,
}

fn eval_path<'d>(start: ElementRef<'d>, path: &str) -> Result<Vec<XItem<'d>>> {
    let steps = parse_steps(path);
    let mut current: Vec<XItem<'d>> = vec![XItem::Node(Node { element: start })];

    for step in steps {
        let mut next: Vec<XItem<'d>> = Vec::new();
        for item in &current {
            let XItem::Node(node) = item else {
                continue;
            };
            let el = node.element;
            if let Some(attr_name) = step.target.strip_prefix('@') {
                match step.axis {
                    Axis::Child | Axis::SelfOnly => {
                        if let Some(val) = el.value().attr(attr_name) {
                            next.push(XItem::Text(val.to_owned()));
                        }
                    }
                    Axis::Descendant => {
                        for desc in descendants_inclusive(el) {
                            if let Some(val) = desc.value().attr(attr_name) {
                                next.push(XItem::Text(val.to_owned()));
                            }
                        }
                    }
                }
                continue;
            }

            if step.target == "text()" {
                match step.axis {
                    Axis::Child => {
                        for child in el.children() {
                            if let ScraperNode::Text(t) = child.value() {
                                next.push(XItem::Text(t.text.to_string()));
                            }
                        }
                    }
                    Axis::Descendant => {
                        for t in el.text() {
                            next.push(XItem::Text(t.to_owned()));
                        }
                    }
                    Axis::SelfOnly => {}
                }
                continue;
            }

            if step.target == "." {
                if predicates_match(el, &step.predicates) {
                    next.push(XItem::Node(*node));
                }
                continue;
            }

            let candidates: Vec<ElementRef<'d>> = match step.axis {
                Axis::Child => el.children().filter_map(ElementRef::wrap).collect(),
                Axis::Descendant => descendants_exclusive(el),
                Axis::SelfOnly => vec![el],
            };

            for cand in candidates {
                let tag_matches = step.target == "*"
                    || cand.value().name().eq_ignore_ascii_case(&step.target);
                if tag_matches && predicates_match(cand, &step.predicates) {
                    next.push(XItem::Node(Node { element: cand }));
                }
            }
        }
        current = next;
    }

    Ok(current)
}

fn descendants_inclusive<'d>(el: ElementRef<'d>) -> Vec<ElementRef<'d>> {
    let mut out = vec![el];
    out.extend(descendants_exclusive(el));
    out
}

fn descendants_exclusive<'d>(el: ElementRef<'d>) -> Vec<ElementRef<'d>> {
    let mut out = Vec::new();
    let mut stack: Vec<ElementRef<'d>> = el.children().filter_map(ElementRef::wrap).collect();
    stack.reverse();
    while let Some(node) = stack.pop() {
        out.push(node);
        let mut kids: Vec<ElementRef<'d>> = node.children().filter_map(ElementRef::wrap).collect();
        kids.reverse();
        stack.extend(kids);
    }
    out
}

fn parse_steps(path: &str) -> Vec<Step> {
    let mut s = path.trim();
    let mut steps = Vec::new();
    if let Some(rest) = s.strip_prefix('.') {
        s = rest;
    }

    while !s.is_empty() {
        let axis = if let Some(rest) = s.strip_prefix("//") {
            s = rest;
            Axis::Descendant
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest;
            Axis::Child
        } else {
            Axis::Child
        };

        // Read segment up to next top-level '/'
        let seg_end = find_top_level_slash(s).unwrap_or(s.len());
        let seg = &s[..seg_end];
        s = &s[seg_end..];

        let (target, predicates) = split_target_and_predicates(seg);
        if !target.is_empty() {
            steps.push(Step {
                axis,
                target,
                predicates,
            });
        }
    }

    steps
}

fn find_top_level_slash(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (idx, ch) in s.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            '/' if depth == 0 => return Some(idx),
            _ => {}
        }
    }
    None
}

fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            c if c == sep && depth == 0 => {
                out.push(&s[start..idx]);
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn split_target_and_predicates(seg: &str) -> (String, Vec<String>) {
    let mut predicates = Vec::new();
    let Some(first_bracket) = seg.find('[') else {
        return (seg.trim().to_owned(), predicates);
    };
    let target = seg[..first_bracket].trim().to_owned();
    let mut rest = &seg[first_bracket..];
    while rest.starts_with('[') {
        let mut depth = 0usize;
        let mut quote: Option<char> = None;
        let mut close_idx = None;
        for (idx, ch) in rest.char_indices() {
            if let Some(q) = quote {
                if ch == q {
                    quote = None;
                }
                continue;
            }
            match ch {
                '\'' | '"' => quote = Some(ch),
                '[' => depth += 1,
                ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close_idx = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(ci) = close_idx {
            predicates.push(rest[1..ci].trim().to_owned());
            rest = rest[ci + 1..].trim_start();
        } else {
            break;
        }
    }
    (target, predicates)
}

fn predicates_match(el: ElementRef<'_>, predicates: &[String]) -> bool {
    predicates.iter().all(|p| eval_predicate(el, p))
}

fn eval_predicate(el: ElementRef<'_>, pred: &str) -> bool {
    let p = pred.trim();
    if p.is_empty() {
        return true;
    }

    // Handle top-level `and`
    if let Some((left, right)) = split_keyword(p, "and") {
        return eval_predicate(el, left) && eval_predicate(el, right);
    }
    // Handle top-level `or`
    if let Some((left, right)) = split_keyword(p, "or") {
        return eval_predicate(el, left) || eval_predicate(el, right);
    }
    // Handle `not(...)`
    if let Some(inner) = p.strip_prefix("not(").and_then(|s| s.strip_suffix(')')) {
        return !eval_predicate(el, inner);
    }

    // Handle `contains(@attr, 'val')`
    if let Some(inner) = p.strip_prefix("contains(").and_then(|s| s.strip_suffix(')')) {
        let parts = split_top_level(inner, ',');
        if parts.len() == 2 {
            let lhs = parts[0].trim();
            let rhs = unquote(parts[1].trim());
            if let Some(attr) = lhs.strip_prefix('@') {
                return el.value().attr(attr).is_some_and(|v| v.contains(rhs));
            }
            if lhs == "." || lhs == "text()" {
                let txt: String = el.text().collect();
                return txt.contains(rhs);
            }
        }
        return false;
    }

    // Handle `@attr='val'` or `@attr="val"`
    if let Some((lhs, rhs)) = p.split_once('=') {
        let lhs = lhs.trim();
        let rhs = unquote(rhs.trim());
        if let Some(attr) = lhs.strip_prefix('@') {
            return el.value().attr(attr) == Some(rhs);
        }
    }

    // Handle `@attr` presence
    if let Some(attr) = p.strip_prefix('@') {
        return el.value().attr(attr).is_some();
    }

    // Handle child/descendant existence predicate like `./a`, `./div[@class='x']`, `a`
    let sub_path = if p.starts_with('.') || p.starts_with('/') {
        p.to_owned()
    } else {
        format!("./{p}")
    };
    eval_path(el, &sub_path).is_ok_and(|items| !items.is_empty())
}

fn split_keyword<'a>(s: &'a str, kw: &str) -> Option<(&'a str, &'a str)> {
    let needle = format!(" {kw} ");
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let bytes = s.as_bytes();
    for (idx, ch) in s.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            ' ' if depth == 0 && idx + needle.len() <= bytes.len() => {
                if &s[idx..idx + needle.len()] == needle {
                    return Some((&s[..idx], &s[idx + needle.len()..]));
                }
            }
            _ => {}
        }
    }
    None
}

fn unquote(s: &str) -> &str {
    if (s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')) {
        &s[1..s.len() - 1]
    } else {
        s
    }
}
