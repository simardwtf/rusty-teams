//! Native controls for omp dialogs. Form HTML is parsed as untrusted data
//! and never rendered: what the user sees is its text, as plain text in
//! document order, and a native control per form control.
//!
//! Most forms come from omp's `ask` tool, whose prompt tells the model to put
//! the question and its context into the form (`<p>`, `<ul>`, `<table>`,
//! `<pre>`, a `<legend>` or a `<p>` before a group) and which inputs it may
//! use. The parser here follows omp's own (`tools/html-form/parse.ts` and
//! `data.ts`, read in omp 19.8.9), so a form reads and answers here as it
//! does in omp's terminal:
//!
//! - every `<input>` that is not a radio, checkbox, hidden or button type is
//!   a text field (`number` and `range` answer with a number when the text
//!   is one), `<textarea>` a multi-line one;
//! - radios and checkboxes that share a type and a name are one group; a
//!   group of two or more gets an "Other" free-text answer, which replaces
//!   a radio's value and is one more entry of a checkbox group's array;
//! - a checkbox group or `<select multiple>` with several options answers
//!   with an array; a lone checkbox or a radio group left empty is omitted;
//! - hidden inputs are sent back as they are;
//! - `required`, `min`, `max` and `pattern` are hints: omp flags a broken
//!   answer itself and never has it blocked.
//!
//! Not shown: pictures (their `alt` text is), and `<booldeck>` card decks,
//! whose form is cancelled.

use std::collections::{HashMap, HashSet};

use ::omp::{AskAnswer, UiAnswer, UiRequest};
use app_ui_kit::settings_controls::{boxed, text_field};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, v_flex};
use gpui_kit::*;
use scraper::{ElementRef, Html, Node, Selector};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::i18n::tr;
use crate::theme;

pub(super) enum Dialog {
    Input { placeholder: String, secret: bool },
    Editor(String),
    Form(Form),
    Ask(Vec<Question>),
}

impl Dialog {
    pub(super) fn parse(request: &UiRequest) -> Option<Self> {
        Some(match request.method.as_str() {
            "input" => Self::Input {
                placeholder: request.raw["placeholder"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                secret: request.raw["secret"].as_bool().unwrap_or_default(),
            },
            "editor" => Self::Editor(request.raw["prefill"].as_str().unwrap_or_default().into()),
            "form" => Self::Form(Form::parse(request.raw["html"].as_str()?)?),
            "ask" => {
                let questions: Vec<Question> =
                    serde_json::from_value(request.raw["questions"].clone()).ok()?;
                let mut ids = HashSet::new();
                if questions.is_empty() || questions.iter().any(|q| !ids.insert(&q.id)) {
                    return None;
                }
                Self::Ask(questions)
            }
            _ => return None,
        })
    }
}

#[derive(Deserialize)]
pub(super) struct Question {
    id: String,
    question: String,
    header: Option<String>,
    options: Vec<AskOption>,
    #[serde(default)]
    multi: bool,
}

#[derive(Deserialize)]
struct AskOption {
    label: String,
    description: Option<String>,
}

/// A form as the card shows it: its text and its controls in document
/// order, and the hidden values that go back with the answer.
pub(super) struct Form {
    blocks: Vec<Block>,
    hidden: Vec<(String, String)>,
}

enum Block {
    Text(Text),
    Field(Field),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextKind {
    /// A paragraph, a list, a table's rows; `\n` separates its lines.
    Body,
    /// A legend or a heading.
    Heading,
    /// A `<pre>` block, kept as written.
    Pre,
}

struct Text {
    kind: TextKind,
    text: String,
}

struct Field {
    name: String,
    /// The control's own label. Empty for a radio or checkbox group: the
    /// legend or the paragraph before it, shown right above, asks its
    /// question.
    label: String,
    kind: FieldKind,
}

enum FieldKind {
    Text {
        value: String,
        placeholder: String,
        read_only: bool,
        multiline: bool,
        /// Answers with a JSON number when the text is one.
        number: bool,
    },
    Choice(Choices),
}

struct Choices {
    /// Checkboxes or `<select multiple>`: any number of options.
    multi: bool,
    /// A single-choice `<select>`: shown as a menu.
    dropdown: bool,
    /// Takes a free-text answer next to its options.
    other: bool,
    options: Vec<Choice>,
}

impl Choices {
    /// Whether the answer is an array (omp's `isArrayChoice`).
    fn answers_with_array(&self) -> bool {
        self.multi && self.options.len() > 1
    }
}

struct Choice {
    label: String,
    value: String,
    checked: bool,
    disabled: bool,
}

/// Elements whose content is never shown.
const SKIPPED: [&str; 11] = [
    "button", "datalist", "head", "iframe", "link", "meta", "noscript", "script", "style",
    "template", "title",
];
/// Elements that end the line before and after them.
const BLOCKS: [&str; 20] = [
    "address",
    "article",
    "aside",
    "blockquote",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figure",
    "figcaption",
    "footer",
    "header",
    "li",
    "main",
    "nav",
    "p",
    "section",
    "tr",
];
const HEADINGS: [&str; 8] = ["h1", "h2", "h3", "h4", "h5", "h6", "legend", "summary"];
const CONTROLS: &str = "input, select, textarea";
/// Deepest nesting a form is read to.
const MAX_DEPTH: usize = 256;

/// Appends `text` with every run of whitespace as one space, none at the
/// start of a line.
fn push_text(out: &mut String, text: &str) {
    for c in text.chars() {
        if !c.is_whitespace() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with([' ', '\n']) {
            out.push(' ');
        }
    }
}

/// A `<br>`: the line ends here.
fn push_break(out: &mut String) {
    out.truncate(out.trim_end_matches(' ').len());
    out.push('\n');
}

/// The text of `element` on one line per `<br>`: no control, no picture but
/// its `alt`.
fn text_of(element: ElementRef<'_>) -> String {
    fn collect(element: ElementRef<'_>, out: &mut String) {
        for child in element.children() {
            match child.value() {
                Node::Text(text) => push_text(out, text),
                Node::Element(el) => {
                    let name = el.name();
                    if SKIPPED.contains(&name)
                        || matches!(name, "input" | "select" | "textarea" | "svg")
                    {
                        continue;
                    }
                    match name {
                        "br" => push_break(out),
                        "img" => push_text(out, el.attr("alt").unwrap_or_default()),
                        _ => {
                            if BLOCKS.contains(&name) || HEADINGS.contains(&name) {
                                push_text(out, " ");
                            }
                            if let Some(child) = ElementRef::wrap(child) {
                                collect(child, out);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = String::new();
    collect(element, &mut out);
    out.trim().to_owned()
}

/// Whether an option already offers "Other", so the group adds none.
fn offers_other(label: &str) -> bool {
    let label = label.trim_start();
    label
        .get(..5)
        .is_some_and(|head| head.eq_ignore_ascii_case("other"))
        && !label[5..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
}

struct Builder<'a> {
    controls: Selector,
    /// The `<label for>` of each control that has an id.
    labels: HashMap<&'a str, ElementRef<'a>>,
    blocks: Vec<Block>,
    hidden: Vec<(String, String)>,
    /// Text since the last block.
    inline: String,
    /// Where each radio or checkbox group is in `blocks`, by type and name.
    groups: HashMap<(bool, &'a str), usize>,
    names: HashSet<&'a str>,
    /// The form holds what the card cannot show.
    unsupported: bool,
}

impl<'a> Builder<'a> {
    fn flush(&mut self, kind: TextKind) {
        let text = self.inline.trim();
        if !text.is_empty() {
            self.blocks.push(Block::Text(Text {
                kind,
                text: text.to_owned(),
            }));
        }
        self.inline.clear();
    }

    fn text(&mut self, kind: TextKind, text: String) {
        self.flush(TextKind::Body);
        if !text.is_empty() {
            self.blocks.push(Block::Text(Text { kind, text }));
        }
    }

    fn children(&mut self, element: ElementRef<'a>) {
        for child in element.children() {
            match child.value() {
                Node::Text(text) => push_text(&mut self.inline, text),
                Node::Element(_) => {
                    if let Some(child) = ElementRef::wrap(child) {
                        self.element(child);
                    }
                }
                _ => {}
            }
        }
    }

    fn element(&mut self, element: ElementRef<'a>) {
        let el = element.value();
        let name = el.name();
        match name {
            _ if SKIPPED.contains(&name) => {}
            "booldeck" => self.unsupported = true,
            "br" => push_break(&mut self.inline),
            "hr" => self.flush(TextKind::Body),
            "input" | "select" | "textarea" => self.control(element, None),
            "label" => self.label(element),
            "ul" | "ol" => self.list(element, name == "ol"),
            "table" => self.table(element),
            "pre" => {
                let text: String = element.text().collect();
                self.text(TextKind::Pre, text.trim_end().to_owned());
            }
            "img" => self.text(
                TextKind::Body,
                el.attr("alt").unwrap_or_default().trim().to_owned(),
            ),
            "svg" => self.text(
                TextKind::Body,
                el.attr("aria-label").unwrap_or_default().trim().to_owned(),
            ),
            "td" | "th" => {
                if !self.inline.is_empty() {
                    self.inline.push_str(" | ");
                }
                self.children(element);
            }
            _ if HEADINGS.contains(&name) => {
                self.flush(TextKind::Body);
                self.children(element);
                self.flush(TextKind::Heading);
            }
            _ if BLOCKS.contains(&name) => {
                self.flush(TextKind::Body);
                self.children(element);
                self.flush(TextKind::Body);
            }
            _ => self.children(element),
        }
    }

    fn has_controls(&self, element: ElementRef<'a>) -> bool {
        element.select(&self.controls).next().is_some()
    }

    fn label(&mut self, element: ElementRef<'a>) {
        let controls: Vec<_> = element.select(&self.controls).collect();
        if controls.is_empty() {
            // The label of a control elsewhere is shown with that control.
            let elsewhere = element
                .value()
                .attr("for")
                .and_then(|id| self.labels.get(id))
                .is_some_and(|label| label.id() == element.id());
            if !elsewhere {
                self.children(element);
            }
            return;
        }
        let text = text_of(element);
        for control in controls {
            self.control(control, Some(&text));
        }
    }

    /// A list without controls is one block, a line per item.
    fn list(&mut self, element: ElementRef<'a>, ordered: bool) {
        self.flush(TextKind::Body);
        if self.has_controls(element) {
            self.children(element);
            self.flush(TextKind::Body);
            return;
        }
        let items: Vec<String> = element
            .children()
            .filter_map(ElementRef::wrap)
            .filter(|item| item.value().name() == "li")
            .map(text_of)
            .filter(|item| !item.is_empty())
            .enumerate()
            .map(|(index, item)| {
                if ordered {
                    format!("{}. {item}", index + 1)
                } else {
                    format!("- {item}")
                }
            })
            .collect();
        self.text(TextKind::Body, items.join("\n"));
    }

    /// A table without controls is one block, a line per row.
    fn table(&mut self, element: ElementRef<'a>) {
        self.flush(TextKind::Body);
        if self.has_controls(element) {
            self.children(element);
            self.flush(TextKind::Body);
            return;
        }
        let rows: Vec<String> = element
            .descendants()
            .filter_map(ElementRef::wrap)
            .filter(|row| row.value().name() == "tr")
            .map(|row| {
                row.children()
                    .filter_map(ElementRef::wrap)
                    .filter(|cell| matches!(cell.value().name(), "td" | "th"))
                    .map(text_of)
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .filter(|row| !row.is_empty())
            .collect();
        self.text(TextKind::Body, rows.join("\n"));
    }

    /// The label a control has outside a `<label>` around it.
    fn own_label(&self, element: ElementRef<'a>) -> String {
        let el = element.value();
        el.id()
            .and_then(|id| self.labels.get(id))
            .map(|label| text_of(*label))
            .filter(|text| !text.is_empty())
            .or_else(|| {
                el.attr("aria-label")
                    .or_else(|| el.attr("title"))
                    .map(|text| text.trim().to_owned())
            })
            .unwrap_or_default()
    }

    fn control(&mut self, element: ElementRef<'a>, label: Option<&str>) {
        self.flush(TextKind::Body);
        let el = element.value();
        let name = el.attr("name").unwrap_or_default();
        let kind = el.attr("type").unwrap_or("text").to_ascii_lowercase();
        let input = el.name() == "input";
        if input && kind == "hidden" {
            if !name.is_empty() {
                self.hidden
                    .push((name.to_owned(), el.attr("value").unwrap_or_default().into()));
            }
            return;
        }
        let no_field = input
            && matches!(
                kind.as_str(),
                "button" | "file" | "image" | "reset" | "submit"
            );
        // A control without a name has no place in the answer.
        if no_field || name.is_empty() {
            return;
        }
        let label = match label {
            Some(text) if !text.is_empty() => text.to_owned(),
            _ => self.own_label(element),
        };
        if input && matches!(kind.as_str(), "radio" | "checkbox") {
            self.option(element, name, kind == "checkbox", label);
            return;
        }
        let kind = match el.name() {
            "select" => {
                let multi = el.attr("multiple").is_some();
                let mut options: Vec<Choice> = element
                    .descendants()
                    .filter_map(ElementRef::wrap)
                    .filter(|option| option.value().name() == "option")
                    .map(|option| {
                        let label = text_of(option);
                        Choice {
                            value: option.value().attr("value").unwrap_or(&label).into(),
                            label,
                            checked: option.value().attr("selected").is_some(),
                            disabled: option.value().attr("disabled").is_some(),
                        }
                    })
                    .collect();
                if !multi {
                    // One option is always chosen: the last one selected,
                    // else the first that can be.
                    let chosen = options
                        .iter()
                        .rposition(|option| option.checked && !option.disabled)
                        .or_else(|| options.iter().position(|option| !option.disabled));
                    for (index, option) in options.iter_mut().enumerate() {
                        option.checked = Some(index) == chosen;
                    }
                }
                FieldKind::Choice(Choices {
                    multi,
                    dropdown: !multi,
                    other: false,
                    options,
                })
            }
            tag => FieldKind::Text {
                value: if tag == "textarea" {
                    element.text().collect()
                } else {
                    el.attr("value").unwrap_or_default().into()
                },
                placeholder: el.attr("placeholder").unwrap_or_default().into(),
                read_only: el.attr("readonly").is_some(),
                multiline: tag == "textarea",
                number: input && matches!(kind.as_str(), "number" | "range"),
            },
        };
        // Two controls of one name: which one answers is not the card's to
        // decide.
        if !self.names.insert(name) {
            self.unsupported = true;
            return;
        }
        let label = match (&kind, label.is_empty()) {
            (FieldKind::Text { .. }, true) => name.replace(['_', '-'], " "),
            _ => label,
        };
        self.blocks.push(Block::Field(Field {
            name: name.to_owned(),
            label,
            kind,
        }));
    }

    /// One radio or checkbox: an option of the group of its type and name.
    fn option(&mut self, element: ElementRef<'a>, name: &'a str, multi: bool, label: String) {
        let el = element.value();
        let value = el.attr("value").unwrap_or("on");
        let option = Choice {
            label: if label.is_empty() {
                value.to_owned()
            } else {
                label
            },
            value: value.to_owned(),
            checked: el.attr("checked").is_some(),
            disabled: el.attr("disabled").is_some(),
        };
        if let Some(at) = self.groups.get(&(multi, name)).copied() {
            let Block::Field(Field {
                kind: FieldKind::Choice(group),
                ..
            }) = &mut self.blocks[at]
            else {
                unreachable!("groups index choice fields");
            };
            // The last checked radio is the chosen one.
            if !multi && option.checked && !option.disabled {
                for other in &mut group.options {
                    other.checked = false;
                }
            }
            group.options.push(option);
            return;
        }
        if !self.names.insert(name) {
            self.unsupported = true;
            return;
        }
        self.groups.insert((multi, name), self.blocks.len());
        self.blocks.push(Block::Field(Field {
            name: name.to_owned(),
            label: String::new(),
            kind: FieldKind::Choice(Choices {
                multi,
                dropdown: false,
                other: false,
                options: vec![option],
            }),
        }));
    }
}

impl Form {
    /// `None` when there is nothing to answer, or something the card cannot
    /// show: the request is then cancelled.
    fn parse(source: &str) -> Option<Self> {
        let document = Html::parse_fragment(source);
        let selector = |s| Selector::parse(s).expect("static form selector");
        // As omp: the first form, or everything when there is none.
        let root = document
            .select(&selector("form"))
            .next()
            .unwrap_or_else(|| document.root_element());
        // The walk below recurses once per level: a deeper form is refused.
        let mut pending = vec![(*root, 0)];
        while let Some((node, depth)) = pending.pop() {
            if depth > MAX_DEPTH {
                return None;
            }
            pending.extend(node.children().map(|child| (child, depth + 1)));
        }
        let controls = selector(CONTROLS);
        let ids: HashSet<&str> = root
            .select(&controls)
            .filter_map(|control| control.value().id())
            .collect();
        let mut labels = HashMap::new();
        for label in root.select(&selector("label[for]")) {
            if let Some(id) = label.value().attr("for").filter(|id| ids.contains(id)) {
                labels.entry(id).or_insert(label);
            }
        }
        let mut builder = Builder {
            controls,
            labels,
            blocks: Vec::new(),
            hidden: Vec::new(),
            inline: String::new(),
            groups: HashMap::new(),
            names: HashSet::new(),
            unsupported: false,
        };
        builder.children(root);
        builder.flush(TextKind::Body);
        let Builder {
            mut blocks,
            hidden,
            unsupported,
            ..
        } = builder;
        let mut fields = 0;
        for block in &mut blocks {
            let Block::Field(field) = block else { continue };
            fields += 1;
            if let FieldKind::Choice(group) = &mut field.kind
                && !group.dropdown
                && group.options.len() > 1
            {
                group.other = !group.options.iter().any(|o| offers_other(&o.label));
            }
        }
        (!unsupported && fields > 0).then_some(Self { blocks, hidden })
    }
}

struct ChoiceInput {
    spec: Choices,
    checked: Vec<bool>,
    /// The free-text answer, where the choice takes one.
    other: Option<Entity<InputState>>,
}

impl ChoiceInput {
    fn new(spec: Choices, window: &mut Window, cx: &mut App) -> Self {
        let checked = spec
            .options
            .iter()
            .map(|item| item.checked && !item.disabled)
            .collect();
        // Typed text adds to a multiple choice and replaces a single one.
        let other = spec.other.then(|| {
            let placeholder = tr(if spec.multi {
                "omp.approval.ask_text"
            } else {
                "omp.approval.ask_instead"
            });
            text_input("", &placeholder, false, window, cx)
        });
        Self {
            spec,
            checked,
            other,
        }
    }

    fn choose(&mut self, index: usize) {
        if self.spec.options[index].disabled {
            return;
        }
        if self.spec.multi {
            self.checked[index] = !self.checked[index];
        } else {
            self.checked.fill(false);
            self.checked[index] = true;
        }
    }

    fn values(&self) -> impl Iterator<Item = &str> {
        self.spec
            .options
            .iter()
            .zip(&self.checked)
            .filter_map(|(item, checked)| checked.then_some(item.value.as_str()))
    }

    /// The typed free-text answer, if any.
    fn other(&self, cx: &App) -> Option<String> {
        let text = self.other.as_ref()?.read(cx).value();
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// The form value, as omp computes it (`choiceValue`): the typed text is
    /// one more entry of an array and takes the place of a single value.
    fn value(&self, cx: &App) -> Option<Value> {
        let other = self.other(cx);
        if self.spec.answers_with_array() {
            Some(Value::Array(
                self.values()
                    .map(str::to_owned)
                    .chain(other)
                    .map(Value::String)
                    .collect(),
            ))
        } else {
            other
                .or_else(|| self.values().next().map(str::to_owned))
                .map(Value::String)
        }
    }

    fn render(&self, field: usize, entity: Entity<DialogFields>, cx: &App) -> AnyElement {
        let choose = move |index, cx: &mut App| {
            entity.update(cx, |fields, cx| {
                fields.choice_mut(field).choose(index);
                cx.notify();
            });
        };
        let options: AnyElement = if self.spec.dropdown {
            let items: Vec<_> = self
                .spec
                .options
                .iter()
                .zip(&self.checked)
                .map(|(item, checked)| (item.label.clone(), item.disabled, *checked))
                .collect();
            let label = items
                .iter()
                .find(|(_, _, checked)| *checked)
                .map(|(label, _, _)| label.clone())
                .unwrap_or_default();
            Button::new(("select", field))
                .outline()
                .w_full()
                .label(label)
                .icon(IconName::ChevronDown)
                .dropdown_menu(move |mut menu, _, _| {
                    for (i, (label, disabled, checked)) in items.iter().enumerate() {
                        if !disabled {
                            let choose = choose.clone();
                            menu = menu.item(
                                PopupMenuItem::new(label.clone())
                                    .checked(*checked)
                                    .on_click(move |_, _, cx| choose(i, cx)),
                            );
                        }
                    }
                    menu.max_h(px(240.)).scrollable(true)
                })
                .listbox()
                .into_any_element()
        } else if self.spec.multi {
            v_flex()
                .gap(px(4.))
                .children(self.spec.options.iter().enumerate().map(|(i, item)| {
                    let choose = choose.clone();
                    Checkbox::new(SharedString::from(format!("choice-{field}-{i}")))
                        .label(item.label.clone())
                        .checked(self.checked[i])
                        .disabled(item.disabled)
                        .on_click(move |_, _, cx| choose(i, cx))
                }))
                .into_any_element()
        } else {
            RadioGroup::new(("choices", field))
                .selected_index(self.checked.iter().position(|on| *on))
                .children(self.spec.options.iter().enumerate().map(|(i, item)| {
                    Radio::new(SharedString::from(format!("choice-{field}-{i}")))
                        .label(item.label.clone())
                        .disabled(item.disabled)
                }))
                .on_click(move |index, _, cx| choose(*index, cx))
                .into_any_element()
        };
        v_flex()
            .gap(px(4.))
            .child(options)
            .children(
                self.other
                    .as_ref()
                    .map(|other| text_field(other, false, false, cx)),
            )
            .into_any_element()
    }
}

fn text_input(
    value: &str,
    placeholder: &str,
    masked: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<InputState> {
    cx.new(|cx| {
        let mut state = InputState::new(window, cx)
            .placeholder(placeholder.to_owned())
            .masked(masked);
        state.set_value(value.to_owned(), window, cx);
        state
    })
}

fn text_area(
    value: String,
    placeholder: String,
    window: &mut Window,
    cx: &mut App,
) -> Entity<TextareaState> {
    cx.new(|cx| {
        let mut area = TextareaState::new(window, cx)
            .auto_grow(3, 8)
            .placeholder(placeholder);
        area.set_value(value, window, cx);
        area
    })
}

/// What a number field answers with: the number when the text is one, as
/// omp's `textValue` does, else the text as typed.
fn number_or_text(text: String) -> Value {
    let typed = text.trim();
    let number = typed.parse::<f64>().ok().filter(|n| n.is_finite());
    // Whole numbers go out without a fraction, as JSON from JavaScript does.
    let whole = number.filter(|n| n.fract() == 0.0 && n.abs() < 9.0e15);
    match (whole, number) {
        (Some(whole), _) => Value::from(whole as i64),
        (None, Some(number)) => Value::from(number),
        (None, None) => Value::String(text),
    }
}

enum FormInput {
    Line {
        state: Entity<InputState>,
        read_only: bool,
        number: bool,
    },
    Area(Entity<TextareaState>),
    Choice(ChoiceInput),
}

struct FormField {
    name: String,
    label: String,
    input: FormInput,
}

enum FormBlock {
    Text(Text),
    Field(FormField),
}

struct AskInput {
    id: String,
    header: Option<String>,
    question: String,
    choices: ChoiceInput,
}

enum Inputs {
    Input(Entity<InputState>),
    Editor(Entity<TextareaState>),
    Form {
        blocks: Vec<FormBlock>,
        hidden: Vec<(String, String)>,
    },
    Ask(Vec<AskInput>),
}

pub(super) struct DialogFields {
    inputs: Inputs,
}

impl DialogFields {
    pub(super) fn new(dialog: Dialog, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let inputs = match dialog {
            Dialog::Input {
                placeholder,
                secret,
            } => Inputs::Input(text_input("", &placeholder, secret, window, cx)),
            Dialog::Editor(prefill) => {
                Inputs::Editor(text_area(prefill, String::new(), window, cx))
            }
            Dialog::Form(Form { blocks, hidden }) => Inputs::Form {
                blocks: blocks
                    .into_iter()
                    .map(|block| match block {
                        Block::Text(text) => FormBlock::Text(text),
                        Block::Field(field) => FormBlock::Field(FormField {
                            name: field.name,
                            label: field.label,
                            input: match field.kind {
                                FieldKind::Text {
                                    value,
                                    placeholder,
                                    multiline: true,
                                    ..
                                } => FormInput::Area(text_area(value, placeholder, window, cx)),
                                FieldKind::Text {
                                    value,
                                    placeholder,
                                    read_only,
                                    number,
                                    ..
                                } => FormInput::Line {
                                    state: text_input(&value, &placeholder, false, window, cx),
                                    read_only,
                                    number,
                                },
                                FieldKind::Choice(spec) => {
                                    FormInput::Choice(ChoiceInput::new(spec, window, cx))
                                }
                            },
                        }),
                    })
                    .collect(),
                hidden,
            },
            Dialog::Ask(questions) => Inputs::Ask(
                questions
                    .into_iter()
                    .map(|q| AskInput {
                        id: q.id,
                        header: q.header,
                        question: q.question,
                        choices: ChoiceInput::new(
                            Choices {
                                multi: q.multi,
                                dropdown: false,
                                other: true,
                                options: q
                                    .options
                                    .into_iter()
                                    .map(|o| Choice {
                                        label: o.description.map_or_else(
                                            || o.label.clone(),
                                            |d| format!("{} — {d}", o.label),
                                        ),
                                        value: o.label,
                                        checked: false,
                                        disabled: false,
                                    })
                                    .collect(),
                            },
                            window,
                            cx,
                        ),
                    })
                    .collect(),
            ),
        };
        Self { inputs }
    }

    /// The choice at `index`: a form's block, or an ask dialog's question.
    fn choice_mut(&mut self, index: usize) -> &mut ChoiceInput {
        match &mut self.inputs {
            Inputs::Form { blocks, .. } => match &mut blocks[index] {
                FormBlock::Field(FormField {
                    input: FormInput::Choice(choice),
                    ..
                }) => choice,
                _ => unreachable!("only a choice renders with its index"),
            },
            Inputs::Ask(questions) => &mut questions[index].choices,
            _ => unreachable!("only forms and ask dialogs have choices"),
        }
    }

    /// The answer as it stands. Nothing holds it back: omp flags a broken
    /// or missing value itself.
    pub(super) fn submit(&self, cx: &App) -> UiAnswer {
        match &self.inputs {
            Inputs::Input(input) => UiAnswer::Value(input.read(cx).value().to_string()),
            Inputs::Editor(area) => UiAnswer::Value(area.read(cx).value().to_string()),
            Inputs::Form { blocks, hidden } => {
                let mut values: Map<String, Value> = hidden
                    .iter()
                    .map(|(name, value)| (name.clone(), Value::String(value.clone())))
                    .collect();
                for block in blocks {
                    let FormBlock::Field(field) = block else {
                        continue;
                    };
                    let value = match &field.input {
                        FormInput::Line { state, number, .. } => {
                            let text = state.read(cx).value().to_string();
                            Some(if *number {
                                number_or_text(text)
                            } else {
                                Value::String(text)
                            })
                        }
                        FormInput::Area(area) => {
                            Some(Value::String(area.read(cx).value().to_string()))
                        }
                        FormInput::Choice(choice) => choice.value(cx),
                    };
                    if let Some(value) = value {
                        values.insert(field.name.clone(), value);
                    }
                }
                UiAnswer::Data(values)
            }
            Inputs::Ask(questions) => UiAnswer::Ask(
                questions
                    .iter()
                    .map(|q| {
                        let custom_input = q.choices.other(cx);
                        let selected_options = if q.choices.spec.multi || custom_input.is_none() {
                            q.choices.values().map(str::to_owned).collect()
                        } else {
                            Vec::new()
                        };
                        AskAnswer {
                            id: q.id.clone(),
                            selected_options,
                            custom_input,
                        }
                    })
                    .collect(),
            ),
        }
    }
}

/// A block of the form's own text, one element per line.
fn text_block(block: &Text, cx: &App) -> AnyElement {
    let lines = v_flex().w_full().children(block.text.lines().map(|line| {
        // An empty element has no height: a blank line keeps its own.
        div().child(if line.is_empty() { " " } else { line }.to_owned())
    }));
    match block.kind {
        TextKind::Body => lines
            .text_size(px(12.))
            .text_color(theme::text_soft())
            .into_any_element(),
        TextKind::Heading => lines
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .into_any_element(),
        TextKind::Pre => lines
            .px(px(12.))
            .py(px(6.))
            .rounded(px(8.))
            .bg(theme::surface())
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(px(12.))
            .text_color(theme::text_soft())
            .into_any_element(),
    }
}

impl Render for DialogFields {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let label = |text: &str| super::setting_widgets::note(text.to_owned(), theme::text_soft());
        let area = |area: &Entity<TextareaState>, cx: &App| {
            boxed(
                Textarea::new(area).appearance(false).bordered(false),
                false,
                cx,
            )
        };
        let entity = cx.entity();
        match &self.inputs {
            Inputs::Input(input) => v_flex().child(text_field(input, false, false, cx)),
            Inputs::Editor(editor) => v_flex().child(area(editor, cx)),
            Inputs::Form { blocks, .. } => {
                v_flex()
                    .gap(px(8.))
                    .children(blocks.iter().enumerate().map(|(i, block)| {
                        let field = match block {
                            FormBlock::Text(text) => return text_block(text, cx),
                            FormBlock::Field(field) => field,
                        };
                        let control = match &field.input {
                            FormInput::Line {
                                state,
                                read_only: true,
                                ..
                            } => super::setting_widgets::read_only(
                                state.read(cx).value().to_string(),
                            ),
                            FormInput::Line { state, .. } => {
                                text_field(state, false, false, cx).into_any_element()
                            }
                            FormInput::Area(state) => area(state, cx).into_any_element(),
                            FormInput::Choice(choice) => choice.render(i, entity.clone(), cx),
                        };
                        v_flex()
                            .gap(px(4.))
                            .children((!field.label.is_empty()).then(|| label(&field.label)))
                            .child(control)
                            .into_any_element()
                    }))
            }
            Inputs::Ask(questions) => {
                v_flex()
                    .gap(px(8.))
                    .children(questions.iter().enumerate().map(|(i, q)| {
                        v_flex()
                            .gap(px(4.))
                            .children(q.header.as_deref().map(label))
                            .child(label(&q.question))
                            .child(q.choices.render(i, entity.clone(), cx))
                    }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Dialog, DialogFields, FormBlock, FormInput, Inputs, TextKind};
    use ::omp::{AskAnswer, UiAnswer, UiRequest};
    use gpui_kit::{Entity, TestAppContext, VisualTestContext};
    use serde_json::{Value, json};

    /// The first example form of omp's `ask` tool prompt (omp 19.8.9): a
    /// choice with context and a number.
    const OMP_CHOICE_EXAMPLE: &str = r#"<form>
  <p>Sessions live in memory and are lost on restart.</p>
  <fieldset>
    <legend>Session store</legend>
    <label><input type="radio" name="store" value="sqlite" checked> SQLite: one file, no new service</label>
    <label><input type="radio" name="store" value="redis"> Redis: shared across instances, needs ops</label>
  </fieldset>
  <label>Session lifetime (days) <input type="number" name="ttl_days" value="30" min="1"></label>
</form>"#;

    /// The second example of that prompt: a deck of yes/no cards.
    const OMP_DECK_EXAMPLE: &str = r#"<form>
  <p>Which findings should I fix?</p>
  <booldeck yes="Fix" no="Ignore">
    <card name="n_plus_one">
      <pre class="mermaid">flowchart LR
  orders --> q1
  orders --> q2</pre>
      <p>N+1 queries in /orders</p>
    </card>
    <card name="stale_badge"><img src="shots/badge.png" alt="Badge after logout"><p>Badge count lags after logout</p></card>
  </booldeck>
</form>"#;

    fn request(method: &str, raw: Value) -> UiRequest {
        UiRequest {
            id: method.into(),
            method: method.into(),
            title: None,
            options: Vec::new(),
            approval: false,
            tool_call_id: None,
            raw,
        }
    }

    fn form(html: &str) -> Option<Dialog> {
        Dialog::parse(&request("form", json!({ "html": html })))
    }

    fn open(
        dialog: Dialog,
        cx: &mut TestAppContext,
    ) -> (Entity<DialogFields>, &mut VisualTestContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::apply(cx);
        });
        cx.add_window_view(|window, cx| DialogFields::new(dialog, window, cx))
    }

    /// What the card shows, top to bottom: `# ` a heading, `` ` `` a
    /// preformatted block, `[name] label` a control.
    fn outline(fields: &DialogFields) -> Vec<String> {
        let Inputs::Form { blocks, .. } = &fields.inputs else {
            panic!("not a form");
        };
        blocks
            .iter()
            .map(|block| match block {
                FormBlock::Text(text) => match text.kind {
                    TextKind::Body => text.text.clone(),
                    TextKind::Heading => format!("# {}", text.text),
                    TextKind::Pre => format!("`{}`", text.text),
                },
                FormBlock::Field(field) => format!("[{}] {}", field.name, field.label)
                    .trim_end()
                    .to_owned(),
            })
            .collect()
    }

    /// The block index of the control named `name`.
    fn at(fields: &DialogFields, name: &str) -> usize {
        let Inputs::Form { blocks, .. } = &fields.inputs else {
            panic!("not a form");
        };
        blocks
            .iter()
            .position(|block| matches!(block, FormBlock::Field(field) if field.name == name))
            .unwrap_or_else(|| panic!("no control {name}"))
    }

    /// The labels of the options of the choice named `name`.
    fn options(fields: &mut DialogFields, name: &str) -> Vec<String> {
        let at = at(fields, name);
        let choice = fields.choice_mut(at);
        choice
            .spec
            .options
            .iter()
            .map(|option| option.label.clone())
            .collect()
    }

    /// Types `text` into the line or area named `name`, or into the free
    /// text of the choice of that name.
    fn type_into(
        fields: &mut DialogFields,
        name: &str,
        text: &str,
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<DialogFields>,
    ) {
        let at = at(fields, name);
        let Inputs::Form { blocks, .. } = &fields.inputs else {
            unreachable!();
        };
        let FormBlock::Field(field) = &blocks[at] else {
            unreachable!();
        };
        match &field.input {
            FormInput::Line { state, .. } => {
                state.update(cx, |state, cx| state.set_value(text.to_owned(), window, cx));
            }
            FormInput::Area(area) => {
                area.update(cx, |area, cx| area.set_value(text.to_owned(), window, cx));
            }
            FormInput::Choice(choice) => choice
                .other
                .as_ref()
                .unwrap_or_else(|| panic!("{name} takes no free text"))
                .update(cx, |state, cx| state.set_value(text.to_owned(), window, cx)),
        }
    }

    fn data(fields: &DialogFields, cx: &gpui_kit::App) -> Value {
        match fields.submit(cx) {
            UiAnswer::Data(values) => Value::Object(values),
            other => panic!("not form data: {other:?}"),
        }
    }

    #[gpui_kit::test]
    fn recorded_form_submits_edited_native_fields(cx: &mut TestAppContext) {
        let raw: Value =
            serde_json::from_str(include_str!("../../../omp/tests/fixtures/form.jsonl")).unwrap();
        let (fields, cx) = open(Dialog::parse(&request("form", raw)).unwrap(), cx);
        cx.update(|window, cx| {
            fields.update(cx, |fields, cx| {
                assert_eq!(
                    outline(fields),
                    [
                        "# Choose deployment settings",
                        "[project] Project",
                        "[region]",
                        "[checks]",
                        "[environment] Environment",
                    ]
                );
                type_into(fields, "project", "updated", window, cx);
                let (region, checks, environment) = (
                    at(fields, "region"),
                    at(fields, "checks"),
                    at(fields, "environment"),
                );
                fields.choice_mut(region).choose(1);
                fields.choice_mut(checks).choose(1);
                fields.choice_mut(environment).choose(0);
                assert_eq!(
                    data(fields, cx),
                    json!({
                        "project": "updated", "region": "us",
                        "checks": ["lint", "test"], "environment": "dev"
                    })
                );
            })
        });
    }

    /// omp's own example: the paragraph and the legend that ask the question
    /// are shown where the form has them, the group carries no control name
    /// as its label, and the number goes back as a number.
    #[gpui_kit::test]
    fn omps_example_form_shows_its_question_and_answers_as_omp_documents(cx: &mut TestAppContext) {
        let (fields, cx) = open(
            form(OMP_CHOICE_EXAMPLE).expect("omp's example is shown"),
            cx,
        );
        cx.update(|window, cx| {
            fields.update(cx, |fields, cx| {
                assert_eq!(
                    outline(fields),
                    [
                        "Sessions live in memory and are lost on restart.",
                        "# Session store",
                        "[store]",
                        "[ttl_days] Session lifetime (days)",
                    ]
                );
                assert_eq!(
                    options(fields, "store"),
                    [
                        "SQLite: one file, no new service",
                        "Redis: shared across instances, needs ops",
                    ]
                );
                // Untouched: the model's recommendation.
                assert_eq!(data(fields, cx), json!({"store": "sqlite", "ttl_days": 30}));

                let store = at(fields, "store");
                fields.choice_mut(store).choose(1);
                type_into(fields, "ttl_days", "14", window, cx);
                assert_eq!(data(fields, cx), json!({"store": "redis", "ttl_days": 14}));
                type_into(fields, "ttl_days", "0.5", window, cx);
                assert_eq!(data(fields, cx)["ttl_days"], json!(0.5));

                // The "Other" answer omp promises for a radio group takes
                // the place of the chosen value.
                type_into(fields, "store", " Postgres ", window, cx);
                assert_eq!(data(fields, cx)["store"], json!("Postgres"));

                // A broken answer is omp's to flag: it is sent, not blocked.
                type_into(fields, "ttl_days", "a week", window, cx);
                assert_eq!(data(fields, cx)["ttl_days"], json!("a week"));
                type_into(fields, "ttl_days", "", window, cx);
                assert_eq!(data(fields, cx)["ttl_days"], json!(""));
            })
        });
    }

    /// The card has no yes/no deck: omp's deck example is cancelled as a
    /// whole and never shown as a form with its cards missing.
    #[test]
    fn omps_deck_example_is_not_shown() {
        assert!(form(OMP_DECK_EXAMPLE).is_none());
    }

    #[gpui_kit::test]
    fn context_is_plain_text_in_document_order(cx: &mut TestAppContext) {
        let html = r#"<form>
            <h3>Migration</h3>
            <p>Two tables change.<br>Nothing is dropped.</p>
            <ul><li>users: <b>new</b> column</li><li>orders: index</li></ul>
            <table><tr><th>Table</th><th>Rows</th></tr><tr><td>users</td><td>12</td></tr></table>
            <pre>ALTER TABLE users
  ADD COLUMN age int;</pre>
            <img src="plan.png" alt="The plan as a diagram">
            <script>alert(1)</script><style>p { color: red }</style>
            <p>Run it now?</p>
            <label><input type="radio" name="run" value="yes"> Yes</label>
            <label><input type="radio" name="run" value="no"> No</label>
            <p>Anything else?</p>
            <textarea name="notes" placeholder="Optional">Keep
the backups</textarea>
        </form>"#;
        let (fields, cx) = open(form(html).unwrap(), cx);
        cx.update(|_, cx| {
            fields.update(cx, |fields, cx| {
                assert_eq!(
                    outline(fields),
                    [
                        "# Migration",
                        "Two tables change.\nNothing is dropped.",
                        "- users: new column\n- orders: index",
                        "Table | Rows\nusers | 12",
                        "`ALTER TABLE users\n  ADD COLUMN age int;`",
                        "The plan as a diagram",
                        "Run it now?",
                        "[run]",
                        "Anything else?",
                        "[notes] notes",
                    ]
                );
                // Nothing chosen: the radio group is left out, as omp does.
                assert_eq!(data(fields, cx), json!({"notes": "Keep\nthe backups"}));
            })
        });
    }

    /// The gallery example of omp's `ask` tool: two fieldsets, a radio and a
    /// checkbox group. Free text adds an entry to the checkbox group's array.
    #[gpui_kit::test]
    fn a_checkbox_group_takes_one_more_typed_answer(cx: &mut TestAppContext) {
        let html = r#"<form>
          <fieldset>
            <legend>Which database should the new service use?</legend>
            <label><input type="radio" name="db" value="postgres" checked> Postgres: relational, JSONB support</label>
            <label><input type="radio" name="db" value="sqlite"> SQLite: embedded, zero-ops</label>
          </fieldset>
          <fieldset>
            <legend>Which auth flows should ship in v1?</legend>
            <label><input type="checkbox" name="auth" value="password" checked> Email + password</label>
            <label><input type="checkbox" name="auth" value="oauth"> OAuth (Google, GitHub)</label>
            <label><input type="checkbox" name="auth" value="saml"> SAML SSO (enterprise; can be deferred)</label>
          </fieldset>
        </form>"#;
        let (fields, cx) = open(form(html).unwrap(), cx);
        cx.update(|window, cx| {
            fields.update(cx, |fields, cx| {
                assert_eq!(
                    outline(fields),
                    [
                        "# Which database should the new service use?",
                        "[db]",
                        "# Which auth flows should ship in v1?",
                        "[auth]",
                    ]
                );
                let auth = at(fields, "auth");
                fields.choice_mut(auth).choose(1);
                assert_eq!(
                    data(fields, cx),
                    json!({"db": "postgres", "auth": ["password", "oauth"]})
                );
                type_into(fields, "auth", "Passkeys", window, cx);
                assert_eq!(
                    data(fields, cx)["auth"],
                    json!(["password", "oauth", "Passkeys"])
                );
                fields.choice_mut(auth).choose(0);
                fields.choice_mut(auth).choose(1);
                assert_eq!(data(fields, cx)["auth"], json!(["Passkeys"]));
            })
        });
    }

    /// The form omp builds for an MCP server's question (its
    /// `elicitationFormHtml`): a message with line breaks, a required text,
    /// a number, a date and a multiple select. Also what never blocks or
    /// shows: `required`, a hidden value, a lone unchecked checkbox, a group
    /// that already offers "Other".
    #[gpui_kit::test]
    fn every_documented_input_is_shown_and_none_blocks(cx: &mut TestAppContext) {
        let html = r#"<form>
<p><strong>tracker</strong> asks:</p>
<p>Open the issue?<br>It goes to the team board.</p>
<input type="hidden" name="token" value="t-1">
<label>Title <input name="title" type="text" required></label>
<label>Estimate <input name="estimate" type="number" min="1" required></label>
<label>Due <input name="due" type="date" placeholder="YYYY-MM-DD"></label>
<label>Contact <input name="contact" type="email"></label>
<label>Link <input name="link" type="url" value="https://example.com/a"></label>
<label>Labels <select name="labels" multiple required><option value="bug">Bug</option><option value="ui" selected>UI</option></select></label>
<label><input type="checkbox" name="notify" value="yes"> Tell the team</label>
<label><input type="radio" name="kind" value="task" required> Task</label>
<label><input type="radio" name="kind" value="other"> Other (say which)</label>
<input type="submit" value="Send"><button>Send</button>
</form>"#;
        let (fields, cx) = open(form(html).unwrap(), cx);
        cx.update(|window, cx| {
            fields.update(cx, |fields, cx| {
                assert_eq!(
                    outline(fields),
                    [
                        "tracker asks:",
                        "Open the issue?\nIt goes to the team board.",
                        "[title] Title",
                        "[estimate] Estimate",
                        "[due] Due",
                        "[contact] Contact",
                        "[link] Link",
                        "[labels] Labels",
                        "[notify]",
                        "[kind]",
                    ]
                );
                // Required fields left empty and an empty required group:
                // the answer goes out as it stands.
                assert_eq!(
                    data(fields, cx),
                    json!({
                        "token": "t-1", "title": "", "estimate": "", "due": "",
                        "contact": "", "link": "https://example.com/a", "labels": ["ui"],
                    })
                );
                let (labels, notify, kind) = (
                    at(fields, "labels"),
                    at(fields, "notify"),
                    at(fields, "kind"),
                );
                assert!(
                    fields.choice_mut(kind).other.is_none(),
                    "it offers Other itself"
                );
                assert!(
                    fields.choice_mut(notify).other.is_none(),
                    "one option is no group"
                );
                fields.choice_mut(labels).choose(0);
                fields.choice_mut(notify).choose(0);
                type_into(fields, "due", "2027-01-31", window, cx);
                type_into(fields, "estimate", "3", window, cx);
                let sent = data(fields, cx);
                assert_eq!(sent["labels"], json!(["bug", "ui"]));
                assert_eq!(sent["notify"], json!("yes"));
                assert_eq!(sent["due"], json!("2027-01-31"));
                assert_eq!(sent["estimate"], json!(3));
            })
        });
    }

    #[test]
    fn a_form_with_nothing_to_answer_or_two_claims_on_one_name_is_not_shown() {
        assert!(form("<form><p>Nothing to fill in.</p></form>").is_none());
        assert!(form(r#"<form><input type="hidden" name="a" value="1"></form>"#).is_none());
        assert!(form(r#"<form><input name="a"><input name="a"></form>"#).is_none());
        assert!(
            form(r#"<form><input name="a"><input type="radio" name="a" value="1"></form>"#)
                .is_none()
        );
        // No <form> around it: omp reads the controls all the same.
        assert!(form(r#"<p>Name?</p><input name="a">"#).is_some());
    }

    /// The HTML comes from a model: a form nested without end must be
    /// refused, not walked until the stack runs out.
    #[test]
    fn a_form_nested_too_deep_is_not_shown() {
        let nested = |depth| {
            format!(
                r#"<form>{}<input name="a">{}</form>"#,
                "<div>".repeat(depth),
                "</div>".repeat(depth)
            )
        };
        assert!(form(&nested(40)).is_some());
        assert!(form(&nested(20_000)).is_none());
    }

    /// An ask dialog's answer: the chosen labels, and the typed text, which
    /// takes the place of a single choice and adds to a multiple one.
    #[gpui_kit::test]
    fn an_ask_answer_carries_the_choice_and_the_typed_text(cx: &mut TestAppContext) {
        let ask = request(
            "ask",
            json!({"questions": [
                {"id": "color", "question": "Which colour?", "header": "Colour",
                 "options": [{"label": "Green", "description": "calm"}, {"label": "Blue"}]},
                {"id": "why", "question": "Why?", "multi": true,
                 "options": [{"label": "Taste"}, {"label": "Brand"}]},
            ]}),
        );
        let (fields, cx) = open(Dialog::parse(&ask).unwrap(), cx);
        let answers = |fields: &DialogFields, cx: &gpui_kit::App| match fields.submit(cx) {
            UiAnswer::Ask(answers) => answers,
            other => panic!("not ask answers: {other:?}"),
        };
        let answer = |id: &str, selected: &[&str], custom: Option<&str>| AskAnswer {
            id: id.into(),
            selected_options: selected.iter().map(|s| (*s).to_owned()).collect(),
            custom_input: custom.map(str::to_owned),
        };
        cx.update(|window, cx| {
            fields.update(cx, |fields, cx| {
                fields.choice_mut(0).choose(0);
                fields.choice_mut(1).choose(1);
                // The label goes back, not the label with its description.
                assert_eq!(
                    answers(fields, cx),
                    [
                        answer("color", &["Green"], None),
                        answer("why", &["Brand"], None)
                    ]
                );
                for question in 0..2 {
                    let text = fields.choice_mut(question).other.clone().unwrap();
                    text.update(cx, |state, cx| state.set_value(" My own ", window, cx));
                }
                assert_eq!(
                    answers(fields, cx),
                    [
                        answer("color", &[], Some("My own")),
                        answer("why", &["Brand"], Some("My own")),
                    ]
                );
            })
        });
    }
}
