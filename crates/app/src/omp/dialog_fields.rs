//! Native controls for omp dialogs. Form HTML is parsed as untrusted data;
//! only the supported controls and plain labels are ever shown.

use std::collections::HashSet;

use ::omp::{AskAnswer, UiAnswer, UiRequest};
use app_ui_kit::settings_controls::{boxed, text_field};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::{Disableable as _, v_flex};
use gpui_kit::*;
use scraper::{ElementRef, Html, Selector};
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

pub(super) struct Form {
    legends: Vec<String>,
    fields: Vec<Field>,
}

struct Field {
    name: String,
    label: String,
    required: bool,
    kind: FieldKind,
}

enum FieldKind {
    Text {
        value: String,
        placeholder: String,
        read_only: bool,
    },
    Choice(Choices),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChoiceKind {
    Radio,
    Checkbox,
    Select,
}

struct Choices {
    kind: ChoiceKind,
    options: Vec<Choice>,
}

struct Choice {
    label: String,
    value: String,
    checked: bool,
    disabled: bool,
}

fn element_text(element: ElementRef<'_>) -> String {
    element
        .descendants()
        .filter_map(|node| {
            let text = node.value().as_text()?;
            (!node
                .ancestors()
                .take_while(|ancestor| ancestor.id() != element.id())
                .filter_map(ElementRef::wrap)
                .any(|ancestor| {
                    matches!(
                        ancestor.value().name(),
                        "select" | "script" | "style" | "template"
                    )
                }))
            .then_some(text.as_ref())
        })
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
}

fn label(element: ElementRef<'_>, form: ElementRef<'_>, labels: &Selector) -> Option<String> {
    let explicit = element.value().id().and_then(|id| {
        form.select(labels)
            .find(|label| label.value().attr("for") == Some(id))
    });
    explicit
        .or_else(|| {
            element
                .ancestors()
                .filter_map(ElementRef::wrap)
                .find(|a| a.value().name() == "label")
        })
        .map(element_text)
        .filter(|text| !text.is_empty())
}

impl Form {
    fn parse(source: &str) -> Option<Self> {
        let document = Html::parse_fragment(source);
        let selector = |s| Selector::parse(s).expect("static form selector");
        let form_selector = selector("form");
        let mut forms = document.select(&form_selector);
        let form = forms.next()?;
        if forms.next().is_some() || form.select(&selector("textarea, button, datalist, booldeck, input[list], [data-other], fieldset[disabled], optgroup")).next().is_some() {
            return None;
        }
        let labels = selector("label");
        let options = selector("option");
        let mut fields: Vec<Field> = Vec::new();
        for element in form.select(&selector("input, select")) {
            let el = element.value();
            let name = el.attr("name").filter(|name| !name.is_empty())?;
            let required = el.attr("required").is_some();
            let kind = if el.name() == "select" {
                if el.attr("multiple").is_some() || el.attr("disabled").is_some() {
                    return None;
                }
                let mut items: Vec<_> = element
                    .select(&options)
                    .map(|option| {
                        let label = element_text(option);
                        Choice {
                            value: option.value().attr("value").unwrap_or(&label).into(),
                            label,
                            checked: option.value().attr("selected").is_some(),
                            disabled: option.value().attr("disabled").is_some(),
                        }
                    })
                    .collect();
                let initial = items
                    .iter()
                    .rposition(|i| i.checked && !i.disabled)
                    .or_else(|| items.iter().position(|i| !i.disabled))?;
                for (index, item) in items.iter_mut().enumerate() {
                    item.checked = index == initial;
                }
                FieldKind::Choice(Choices {
                    kind: ChoiceKind::Select,
                    options: items,
                })
            } else {
                match el
                    .attr("type")
                    .unwrap_or("text")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "text" if el.attr("disabled").is_none() => FieldKind::Text {
                        value: el.attr("value").unwrap_or_default().into(),
                        placeholder: el.attr("placeholder").unwrap_or_default().into(),
                        read_only: el.attr("readonly").is_some(),
                    },
                    kind @ ("radio" | "checkbox") => {
                        let kind = if kind == "radio" {
                            ChoiceKind::Radio
                        } else {
                            ChoiceKind::Checkbox
                        };
                        let value = el.attr("value").unwrap_or("on");
                        let option = Choice {
                            label: label(element, form, &labels).unwrap_or_else(|| value.into()),
                            value: value.into(),
                            checked: el.attr("checked").is_some(),
                            disabled: el.attr("disabled").is_some(),
                        };
                        if let Some(field) = fields.iter_mut().find(|field| field.name == name) {
                            match &mut field.kind {
                                FieldKind::Choice(group) if group.kind == kind => {
                                    if group.options.iter().any(|o| o.value == value) {
                                        return None;
                                    }
                                    if kind == ChoiceKind::Radio
                                        && option.checked
                                        && !option.disabled
                                    {
                                        for item in &mut group.options {
                                            item.checked = false;
                                        }
                                    }
                                    group.options.push(option);
                                    field.required |= required;
                                    continue;
                                }
                                _ => return None,
                            }
                        }
                        FieldKind::Choice(Choices {
                            kind,
                            options: vec![option],
                        })
                    }
                    _ => return None,
                }
            };
            if fields.iter().any(|field| field.name == name) {
                return None;
            }
            let label = match &kind {
                FieldKind::Choice(Choices {
                    kind: ChoiceKind::Checkbox | ChoiceKind::Radio,
                    ..
                }) => name.into(),
                _ => label(element, form, &labels).unwrap_or_else(|| name.into()),
            };
            fields.push(Field {
                name: name.into(),
                label,
                required,
                kind,
            });
        }
        if fields.is_empty() {
            return None;
        }
        Some(Self {
            legends: form.select(&selector("legend")).map(element_text).collect(),
            fields,
        })
    }
}

struct ChoiceInput {
    spec: Choices,
    checked: Vec<bool>,
}

impl ChoiceInput {
    fn new(spec: Choices) -> Self {
        let checked = spec
            .options
            .iter()
            .map(|item| item.checked && !item.disabled)
            .collect();
        Self { spec, checked }
    }

    fn choose(&mut self, index: usize) {
        if self.spec.options[index].disabled {
            return;
        }
        if self.spec.kind == ChoiceKind::Checkbox {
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

    fn value(&self) -> Option<Value> {
        let mut values = self.values();
        if self.spec.kind == ChoiceKind::Checkbox && self.spec.options.len() > 1 {
            Some(Value::Array(
                values.map(|v| Value::String(v.into())).collect(),
            ))
        } else {
            values.next().map(|v| Value::String(v.into()))
        }
    }

    fn render(&self, field: usize, entity: Entity<DialogFields>) -> AnyElement {
        let choose = move |index, cx: &mut App| {
            entity.update(cx, |fields, cx| {
                fields.choice_mut(field).choose(index);
                cx.notify();
            });
        };
        match self.spec.kind {
            ChoiceKind::Checkbox => v_flex()
                .gap(px(4.))
                .children(self.spec.options.iter().enumerate().map(|(i, item)| {
                    let choose = choose.clone();
                    Checkbox::new(SharedString::from(format!("choice-{field}-{i}")))
                        .label(item.label.clone())
                        .checked(self.checked[i])
                        .disabled(item.disabled)
                        .on_click(move |_, _, cx| choose(i, cx))
                }))
                .into_any_element(),
            ChoiceKind::Radio => RadioGroup::new(("choices", field))
                .selected_index(self.checked.iter().position(|on| *on))
                .children(self.spec.options.iter().enumerate().map(|(i, item)| {
                    Radio::new(SharedString::from(format!("choice-{field}-{i}")))
                        .label(item.label.clone())
                        .disabled(item.disabled)
                }))
                .on_click(move |index, _, cx| choose(*index, cx))
                .into_any_element(),
            ChoiceKind::Select => {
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
            }
        }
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

enum FormInput {
    Text(Entity<InputState>, bool),
    Choice(ChoiceInput),
}

struct FormField {
    name: String,
    label: String,
    required: bool,
    input: FormInput,
}

struct AskInput {
    id: String,
    header: Option<String>,
    question: String,
    multi: bool,
    choices: ChoiceInput,
    text: Entity<InputState>,
}

enum Inputs {
    Input(Entity<InputState>),
    Editor(Entity<TextareaState>),
    Form {
        legends: Vec<String>,
        fields: Vec<FormField>,
    },
    Ask(Vec<AskInput>),
}

pub(super) struct DialogFields {
    inputs: Inputs,
    missing: Option<String>,
}

impl DialogFields {
    pub(super) fn new(dialog: Dialog, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let inputs = match dialog {
            Dialog::Input {
                placeholder,
                secret,
            } => Inputs::Input(text_input("", &placeholder, secret, window, cx)),
            Dialog::Editor(prefill) => Inputs::Editor(cx.new(|cx| {
                let mut area = TextareaState::new(window, cx).auto_grow(3, 8);
                area.set_value(prefill, window, cx);
                area
            })),
            Dialog::Form(Form { legends, fields }) => Inputs::Form {
                legends,
                fields: fields
                    .into_iter()
                    .map(|field| FormField {
                        name: field.name,
                        label: field.label,
                        required: field.required,
                        input: match field.kind {
                            FieldKind::Text {
                                value,
                                placeholder,
                                read_only,
                            } => FormInput::Text(
                                text_input(&value, &placeholder, false, window, cx),
                                read_only,
                            ),
                            FieldKind::Choice(spec) => FormInput::Choice(ChoiceInput::new(spec)),
                        },
                    })
                    .collect(),
            },
            Dialog::Ask(questions) => Inputs::Ask(
                questions
                    .into_iter()
                    .map(|q| AskInput {
                        id: q.id,
                        header: q.header,
                        question: q.question,
                        multi: q.multi,
                        choices: ChoiceInput::new(Choices {
                            kind: if q.multi {
                                ChoiceKind::Checkbox
                            } else {
                                ChoiceKind::Radio
                            },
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
                        }),
                        text: text_input(
                            "",
                            &tr(if q.multi {
                                "omp.approval.ask_text"
                            } else {
                                "omp.approval.ask_instead"
                            }),
                            false,
                            window,
                            cx,
                        ),
                    })
                    .collect(),
            ),
        };
        Self {
            inputs,
            missing: None,
        }
    }

    fn choice_mut(&mut self, field: usize) -> &mut ChoiceInput {
        match &mut self.inputs {
            Inputs::Form { fields, .. } => match &mut fields[field].input {
                FormInput::Choice(choice) => choice,
                _ => unreachable!(),
            },
            Inputs::Ask(questions) => &mut questions[field].choices,
            _ => unreachable!(),
        }
    }

    pub(super) fn submit(&mut self, cx: &mut Context<Self>) -> Option<UiAnswer> {
        match self.answer(cx) {
            Ok(answer) => Some(answer),
            Err(label) => {
                self.missing = Some(label);
                cx.notify();
                None
            }
        }
    }

    fn answer(&self, cx: &App) -> Result<UiAnswer, String> {
        Ok(match &self.inputs {
            Inputs::Input(input) => UiAnswer::Value(input.read(cx).value().to_string()),
            Inputs::Editor(area) => UiAnswer::Value(area.read(cx).value().to_string()),
            Inputs::Form { fields, .. } => {
                let mut values = Map::new();
                for field in fields {
                    let value = match &field.input {
                        FormInput::Text(text, _) => {
                            Some(Value::String(text.read(cx).value().to_string()))
                        }
                        FormInput::Choice(choice) => choice.value(),
                    };
                    if field.required
                        && value.as_ref().is_none_or(|value| match value {
                            Value::String(text) => text.trim().is_empty(),
                            Value::Array(items) => items.is_empty(),
                            _ => false,
                        })
                    {
                        return Err(field.label.clone());
                    }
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
                        let text = q.text.read(cx).value();
                        let text = text.trim();
                        let custom_input = (!text.is_empty()).then(|| text.to_owned());
                        let selected_options = if q.multi || custom_input.is_none() {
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
        })
    }
}

impl Render for DialogFields {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let label = |text: &str| super::setting_widgets::note(text.to_owned(), theme::text_soft());
        let entity = cx.entity();
        let fields = match &self.inputs {
            Inputs::Input(input) => v_flex().child(text_field(input, false, false, cx)),
            Inputs::Editor(area) => v_flex().child(boxed(
                Textarea::new(area).appearance(false).bordered(false),
                false,
                cx,
            )),
            Inputs::Form { legends, fields } => v_flex()
                .gap(px(8.))
                .children(legends.iter().map(|legend| label(legend)))
                .children(fields.iter().enumerate().map(|(i, field)| {
                    let control = match &field.input {
                        FormInput::Text(state, true) => {
                            super::setting_widgets::read_only(state.read(cx).value().to_string())
                        }
                        FormInput::Text(state, false) => {
                            text_field(state, false, false, cx).into_any_element()
                        }
                        FormInput::Choice(choice) => choice.render(i, entity.clone()),
                    };
                    v_flex()
                        .gap(px(4.))
                        .child(label(&field.label))
                        .child(control)
                })),
            Inputs::Ask(questions) => {
                v_flex()
                    .gap(px(8.))
                    .children(questions.iter().enumerate().map(|(i, q)| {
                        v_flex()
                            .gap(px(4.))
                            .children(q.header.as_deref().map(label))
                            .child(label(&q.question))
                            .child(q.choices.render(i, entity.clone()))
                            .child(text_field(&q.text, false, false, cx))
                    }))
            }
        };
        fields.children(self.missing.as_ref().map(|name| {
            super::setting_widgets::note(
                crate::i18n::tr_with("omp.approval.required", &[("field", name)]),
                theme::red_soft(),
            )
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{Dialog, DialogFields, FormInput, Inputs};
    use ::omp::{UiAnswer, UiRequest};
    use gpui_kit::TestAppContext;
    use serde_json::{Value, json};

    #[gpui_kit::test]
    fn recorded_form_submits_edited_native_fields(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::apply(cx);
        });
        let raw: Value =
            serde_json::from_str(include_str!("../../../omp/tests/fixtures/form.jsonl")).unwrap();
        let form = Dialog::parse(&UiRequest {
            id: "form".into(),
            method: "form".into(),
            title: None,
            options: Vec::new(),
            approval: false,
            tool_call_id: None,
            raw,
        })
        .unwrap();
        let (fields, cx) = cx.add_window_view(|window, cx| DialogFields::new(form, window, cx));
        cx.update(|window, cx| fields.update(cx, |fields, cx| {
            let Inputs::Form { fields: controls, .. } = &fields.inputs else { panic!("form inputs missing") };
            let FormInput::Text(project, _) = &controls[0].input else { panic!("project control missing") };
            project.update(cx, |state, cx| state.set_value("updated", window, cx));
            fields.choice_mut(1).choose(1);
            fields.choice_mut(2).choose(1);
            fields.choice_mut(3).choose(0);
            assert_eq!(fields.submit(cx), Some(UiAnswer::Data(json!({
                "project": "updated", "region": "us", "checks": ["lint", "test"], "environment": "dev"
            }).as_object().unwrap().clone())));
        }));
    }
}
