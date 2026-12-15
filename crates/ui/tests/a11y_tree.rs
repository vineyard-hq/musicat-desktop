//! Headless regression suite keeping sonorahq/sonora#1101 fixed (NVDA heard silence).
//!
//! A node reaches the AccessKit tree only when its element carries BOTH an id
//! and a role (`Element::a11y_role()` returns `Some`). Each test renders one
//! primitive inside a headless window and snapshots the built element, which is
//! exactly what the frame builder inspects before pushing a node. Add a case
//! here with every new primitive so CI fails when a role or name goes missing.
//!
//! A full `TreeUpdate` dump is not possible here: `TestWindow::a11y_init` is a
//! no-op, so the active flag never flips and `debug_a11y_tree_json` stays
//! `None`. The `NO NODE` lines below are the silence: no role means no node,
//! so a screen reader falls back to announcing the whole window.
//!
//! Switch has no case on purpose: its render boxes the element into
//! `AnyElement`/`AnimationElement` before returning, and neither forwards
//! `a11y_role`, so the built output always reads `role=None` even once the
//! inner div carries a role (the real tree still nests the inner node during
//! prepaint). TabBar, Menu, Modal and Table are out for the same reason: the
//! TabList, Menu, MenuItem, Dialog and Row roles sit on elements nested below
//! what `render` returns, so only a live tree sees them, and the test platform
//! drops the `a11y_init` callbacks, so no headless run ever builds one. Those
//! stay manual-only NVDA passes. `Input` is covered below through a real
//! entity, since its field div carries the role itself.
//!
//! The same goes for the nodes nested below a primitive's own: the named
//! trigger of a `Popover` face, the Tab buttons of a `TabBar`, the positions of
//! menu items, the Link and Label items of `InlineLinks`, the two Slider
//! handles of a `RangeScrubber`, the message Label of a `Modal`, the window control and rail
//! arrow buttons, and
//! the sort state and focused row of a `Table`. `InfoCard`, `Fact`, `Notice`,
//! `Vacancy` and `Kbd` return an `AnyElement` once `spoken` gives them an id,
//! so they are manual passes too.
//! The Expand and Collapse a `Popover` face answers sit on that nested trigger too, so they are
//! a manual pass, while a `Button` that opens something is covered below, and so is `Expands`,
//! the helper the face and every hand-made expandable control are built with. A menu item with a
//! submenu answers them from inside `Menu`, so it is a manual pass as well.
//! `Scrollbar` draws as an entity of its own and returns an `AnyElement` as well, so its
//! ScrollBar role, the name `labelled` gives it and the Increment and Decrement actions that
//! page it are a manual pass too.

use std::{cell::RefCell, rc::Rc};

use gpui::{
    App, AppContext as _, Context, Element, InteractiveElement as _, IntoElement, Render,
    RenderOnce, StatefulInteractiveElement as _, TestAppContext, Window,
    accesskit::{Action, Node, Role},
    div,
    prelude::FluentBuilder as _,
};
use ui::{
    Button, Card, Checkbox, DraggedPin, Expands as _, Field, Form, Glowing as _, Hint, InSet as _,
    Input, Label, OptionCard, OtpInput, Pin, PinKind, Pinnable as _, Radio, RangeScrubber,
    RangeState, Scrubber, ScrubberState, Spot, Theme, Toast,
};

/// Formats what the frame builder would put in the tree for `element`.
fn snapshot(element_name: &str, element: &impl Element) -> String {
    let id = element.id().map(|id| format!("{id:?}"));
    match element.a11y_role() {
        None => format!("{element_name}: NO NODE (id={id:?}, role=None)"),
        Some(role) => {
            let mut node = Node::new(role);
            element.write_a11y_info(&mut node);
            // AccessKit names a label by its value on every platform and ignores its aria label.
            let name = match role {
                Role::Label => node.value(),
                _ => node.label(),
            };
            format!(
                "{element_name}: role={role:?} id={id:?} name={name:?} description={:?} click={} focus={} toggled={:?} value={:?} text={:?} placeholder={:?} selected={:?} expanded={:?} level={:?} step={} expand={} collapse={}",
                node.description(),
                node.supports_action(Action::Click),
                node.supports_action(Action::Focus),
                node.toggled(),
                node.numeric_value(),
                node.value(),
                node.placeholder(),
                node.is_selected(),
                node.is_expanded(),
                node.level(),
                node.supports_action(Action::Increment) && node.supports_action(Action::Decrement),
                node.supports_action(Action::Expand),
                node.supports_action(Action::Collapse),
            )
        }
    }
}

type Inspect = Box<dyn FnOnce(&mut Window, &mut App) -> String + 'static>;

/// Root view that builds one primitive, snapshots it, then draws nothing.
struct Probe {
    log: Rc<RefCell<Vec<String>>>,
    inspect: Option<Inspect>,
}

impl Render for Probe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(inspect) = self.inspect.take() {
            self.log.borrow_mut().push(inspect(window, cx));
        }
        div().into_any_element()
    }
}

/// Opens a headless window whose root builds one primitive and returns the
/// snapshot lines it recorded.
fn open_probe(
    cx: &mut TestAppContext,
    inspect: impl FnOnce(&mut Window, &mut App) -> String + 'static,
) -> Vec<String> {
    cx.update(|cx| cx.set_global(Theme::dark()));
    let log = Rc::new(RefCell::new(Vec::new()));
    let probe_log = log.clone();
    let (_view, probe_cx) = cx.add_window_view(move |_, _| Probe {
        log: probe_log,
        inspect: Some(Box::new(inspect)),
    });
    probe_cx.run_until_parked();
    cx.run_until_parked();
    let lines = log.borrow().clone();
    for line in &lines {
        println!("{line}");
    }
    lines
}

fn rendered(lines: &[String], what: &str) -> Vec<String> {
    assert!(
        !lines.is_empty(),
        "{what}: probe view never rendered, no snapshot to assert on"
    );
    lines.to_vec()
}

#[gpui::test]
async fn button_advertises_role_and_name(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Button::new("play")
            .label("Play")
            .render(window, cx)
            .into_element();
        snapshot("button", &element)
    });
    let lines = rendered(&lines, "button");
    assert!(
        lines.iter().any(|line| line.contains("role=Button")),
        "button exposes no Role::Button, screen readers skip it: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("Play")),
        "button exposes no accessible name, screen readers announce nothing: {lines:?}"
    );
}

#[gpui::test]
async fn icon_only_button_names_itself_from_tooltip(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Button::new("play")
            .icon("icons/play.svg")
            .tooltip("play")
            .render(window, cx)
            .into_element();
        snapshot("icon-button", &element)
    });
    let lines = rendered(&lines, "icon-button");
    assert!(
        lines.iter().any(|line| line.contains("role=Button")),
        "icon-only button exposes no Role::Button, screen readers skip it: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("name=Some")),
        "icon-only button exposes no accessible name for its tooltip: {lines:?}"
    );
}

#[gpui::test]
async fn named_button_reads_its_label_as_description(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Button::new("language-picker")
            .label("English")
            .name("Language")
            .render(window, cx)
            .into_element();
        snapshot("named-button", &element)
    });
    let lines = rendered(&lines, "named-button");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"Language\")")),
        "named button is announced by its visible label instead of its name: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("description=Some(\"English\")")),
        "named button drops its visible label, the current choice goes unheard: {lines:?}"
    );
}

#[gpui::test]
async fn hint_reads_as_image_named_by_its_words(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Hint::new("subsonic", "For Navidrome")
            .render(window, cx)
            .into_element();
        snapshot("hint", &element)
    });
    let lines = rendered(&lines, "hint");
    assert!(
        lines.iter().any(|line| line.contains("role=Image")),
        "hint exposes no Role::Image, screen readers skip it: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"For Navidrome\")")),
        "hint is not named by its words, screen readers announce nothing: {lines:?}"
    );
}

#[gpui::test]
async fn checkbox_advertises_role_and_state(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Checkbox::new("shuffle", true)
            .label("Shuffle")
            .render(window, cx)
            .into_element();
        snapshot("checkbox", &element)
    });
    let lines = rendered(&lines, "checkbox");
    assert!(
        lines.iter().any(|line| line.contains("role=CheckBox")),
        "checkbox exposes no Role::CheckBox, screen readers skip it: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("toggled=Some")),
        "checkbox exposes no toggled state, screen readers cannot announce on/off: {lines:?}"
    );
}

#[gpui::test]
async fn scrubber_advertises_role_and_value(cx: &mut TestAppContext) {
    let state = ScrubberState::new("volume");
    let lines = open_probe(cx, move |window, cx| {
        let element = Scrubber::new(&state, 0.5).render(window, cx).into_element();
        snapshot("scrubber", &element)
    });
    let lines = rendered(&lines, "scrubber");
    assert!(
        lines.iter().any(|line| line.contains("role=Slider")),
        "scrubber exposes no Role::Slider, screen readers skip it: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("0.5")),
        "scrubber exposes no numeric value, screen readers cannot announce position: {lines:?}"
    );
}

/// Keeps the linter honest that every snapshot goes through one formatter.
#[test]
fn snapshot_marks_missing_role_as_no_node() {
    let element = div().into_element();
    assert!(snapshot("plain-div", &element).contains("NO NODE"));
}

#[gpui::test]
async fn radio_advertises_role_and_state(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Radio::new("quality", true)
            .render(window, cx)
            .into_element();
        snapshot("radio", &element)
    });
    let lines = rendered(&lines, "radio");
    assert!(
        lines.iter().any(|line| line.contains("role=RadioButton")),
        "radio exposes no Role::RadioButton, screen readers skip it: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("toggled=Some")),
        "radio exposes no toggled state, screen readers cannot announce on/off: {lines:?}"
    );
}

#[gpui::test]
async fn input_names_itself_from_hint(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let field = cx.new(|cx| Input::new("common-search", cx));
        field.update(cx, |field, cx| {
            snapshot("input", &field.render(window, cx).into_element())
        })
    });
    let lines = rendered(&lines, "input");
    assert!(
        lines.iter().any(|line| line.contains("role=TextInput")),
        "input exposes no Role::TextInput, screen readers skip it: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("name=Some")),
        "input exposes no accessible name for its hint, screen readers announce nothing: {lines:?}"
    );
}

#[gpui::test]
async fn otp_input_reads_as_a_named_field_with_its_code(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let field = cx.new(|cx| OtpInput::new(6, "common-search", cx).grouped(3));
        field.update(cx, |field, cx| {
            field.set_value("12a3", cx);
            snapshot("otp", &field.render(window, cx).into_element())
        })
    });
    let lines = rendered(&lines, "otp");
    assert!(
        lines.iter().any(|line| line.contains("role=TextInput")),
        "otp input exposes no Role::TextInput, screen readers skip it: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("name=Some")),
        "otp input exposes no accessible name, screen readers announce nothing: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("text=Some(\"123\")")),
        "otp input exposes no value or keeps more than its digits: {lines:?}"
    );
}

#[gpui::test]
async fn toast_announces_status_with_message(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Toast::new("saved", "Playlist saved")
            .render(window, cx)
            .into_element();
        snapshot("toast", &element)
    });
    let lines = rendered(&lines, "toast");
    assert!(
        lines.iter().any(|line| line.contains("role=Status")),
        "toast exposes no Role::Status, screen readers skip it: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("Playlist saved")),
        "toast exposes no accessible name for its message, screen readers announce nothing: {lines:?}"
    );
}

#[gpui::test]
async fn toast_with_an_outlined_cancel_keeps_its_status_and_message(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Toast::new("imported", "Playlist imported")
            .outlined_cancel()
            .cancel("Open playlist", |_, _, _| {})
            .action("Review 9 songs", |_, _, _| {})
            .render(window, cx)
            .into_element();
        snapshot("toast-outlined", &element)
    });
    let lines = rendered(&lines, "toast-outlined");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("role=Status") && line.contains("Playlist imported")),
        "a toast whose buttons are both outlined no longer announces its message: {lines:?}"
    );
}

#[gpui::test]
async fn toast_names_itself_for_its_detail_too(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Toast::new("imported", "Playlist imported")
            .detail("179 songs added · 3 repeats kept once")
            .render(window, cx)
            .into_element();
        snapshot("toast-detail", &element)
    });
    let lines = rendered(&lines, "toast-detail");
    // UI Automation reads a status by its name alone, so the counts under the title go in it
    assert!(
        lines.iter().any(|line| line.contains("role=Status")
            && line.contains(
                "name=Some(\"Playlist imported, 179 songs added · 3 repeats kept once\")"
            )),
        "a toast's detail is left out of its name, screen readers miss the counts: {lines:?}"
    );
}

#[gpui::test]
async fn pointerless_button_still_answers_a_screen_reader(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Button::new("dismiss")
            .icon("icons/x.svg")
            .tooltip("common-dismiss")
            .pointerless(true)
            .on_click(|_, _, _| {})
            .render(window, cx)
            .into_element();
        snapshot("pointerless", &element)
    });
    let lines = rendered(&lines, "pointerless");
    // a covered toast lets the pointer through its buttons, yet a screen reader can press them
    assert!(
        lines
            .iter()
            .any(|line| line.contains("role=Button") && line.contains("click=true")),
        "a button the pointer passes through offers no click to a screen reader: {lines:?}"
    );
}

#[gpui::test]
async fn form_reads_as_a_named_form(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let field = cx.new(|cx| Input::new("common-search", cx));
        let element = Form::new("sign-in")
            .name("Sign in")
            .field(Field::new(&field, cx))
            .render(window, cx)
            .into_element();
        snapshot("form", &element)
    });
    let lines = rendered(&lines, "form");
    assert!(
        lines.iter().any(|line| line.contains("role=Form")),
        "form exposes no Role::Form, screen readers cannot tell its fields belong together: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("Sign in")),
        "form exposes no accessible name: {lines:?}"
    );
}

#[gpui::test]
async fn labelled_field_reads_as_a_group_named_for_its_label(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let control = cx.new(|cx| Input::new("common-search", cx));
        let element = Field::new(&control, cx)
            .label("Server address")
            .render(window, cx)
            .into_element();
        snapshot("field", &element)
    });
    let lines = rendered(&lines, "field");
    assert!(
        lines.iter().any(|line| line.contains("role=Group")),
        "labelled field exposes no Role::Group, its label never reaches screen readers: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("Server address")),
        "labelled field is not named for its label: {lines:?}"
    );
}

#[gpui::test]
async fn spoken_text_names_itself_from_its_value(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Label::new("0.45.0")
            .spoken("version")
            .render(window, cx)
            .into_element();
        snapshot("spoken", &element)
    });
    let lines = rendered(&lines, "spoken");
    assert!(
        lines.iter().any(|line| line.contains("role=Label")),
        "spoken text exposes no Role::Label, screen readers skip it: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"0.45.0\")")),
        "spoken text has no value, a label without one is announced as nothing: {lines:?}"
    );
}

#[gpui::test]
async fn spoken_text_with_an_icon_speaks_only_its_words(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Label::new("Song titles may be looked up on other catalogs")
            .icon("icons/info.svg")
            .spoken("lookup-note")
            .render(window, cx)
            .into_element();
        snapshot("spoken-icon", &element)
    });
    let lines = rendered(&lines, "spoken-icon");
    assert!(
        lines.iter().any(|line| line.contains("role=Label")
            && line.contains("name=Some(\"Song titles may be looked up on other catalogs\")")),
        "a note with an icon reads as something other than its words: {lines:?}"
    );
}

#[gpui::test]
async fn steady_text_speaks_only_its_value(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Label::new("48 kHz")
            .steady(["44.1 kHz".into(), "192 kHz".into()])
            .spoken("rate")
            .render(window, cx)
            .into_element();
        snapshot("spoken-steady", &element)
    });
    let lines = rendered(&lines, "spoken-steady");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("role=Label") && line.contains("name=Some(\"48 kHz\")")),
        "steady text is not announced by its value: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("192 kHz")),
        "steady text announces the widths it only measures: {lines:?}"
    );
}

#[gpui::test]
async fn said_text_speaks_in_place_of_what_it_shows(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Label::new("-3:21")
            .spoken("left")
            .said("3 minutes 21 seconds left")
            .render(window, cx)
            .into_element();
        snapshot("spoken-said", &element)
    });
    let lines = rendered(&lines, "spoken-said");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"3 minutes 21 seconds left\")")),
        "said text is not what screen readers hear: {lines:?}"
    );
}

#[gpui::test]
async fn checkbox_takes_a_name_without_a_label(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Checkbox::new("consent", false)
            .name("Share usage")
            .render(window, cx)
            .into_element();
        snapshot("named-checkbox", &element)
    });
    let lines = rendered(&lines, "named-checkbox");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"Share usage\")")),
        "checkbox without a label is announced as nothing but its state: {lines:?}"
    );
}

#[gpui::test]
async fn checkbox_with_a_focus_handle_is_reached_by_the_keyboard(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let focus = cx.focus_handle();
        let element = Checkbox::new("keep-dates", true)
            .label("Keep file date")
            .focus(&focus)
            .render(window, cx)
            .into_element();
        snapshot("focusable-checkbox", &element)
    });
    let lines = rendered(&lines, "focusable-checkbox");
    assert!(
        lines.iter().any(|line| line.contains("focus=true")),
        "checkbox given a focus handle cannot take focus, keyboard users cannot reach it: {lines:?}"
    );
}

#[gpui::test]
async fn reachable_button_is_reached_by_the_keyboard_and_keeps_its_name(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let focus = cx.focus_handle().tab_stop(true);
        let reachable = Button::new("retry")
            .label("Try again")
            .reachable()
            .on_click(|_, _, _| {})
            .render(window, cx)
            .into_element();
        let held = Button::new("find-another")
            .label("Find another")
            .reachable()
            .focus(&focus)
            .on_click(|_, _, _| {})
            .render(window, cx)
            .into_element();
        let disabled = Button::new("busy")
            .label("Try again")
            .reachable()
            .disabled(true)
            .render(window, cx)
            .into_element();
        let plain = Button::new("plain")
            .label("Plain")
            .on_click(|_, _, _| {})
            .render(window, cx)
            .into_element();
        [
            snapshot("reachable-button", &reachable),
            snapshot("held-button", &held),
            snapshot("disabled-button", &disabled),
            snapshot("plain-button", &plain),
        ]
        .join("\n")
    });
    let lines = rendered(&lines, "reachable-button");
    let line = |what: &str| {
        lines
            .iter()
            .flat_map(|line| line.lines())
            .find(|line| line.starts_with(what))
            .unwrap_or_default()
            .to_owned()
    };
    for what in ["reachable-button", "held-button"] {
        let line = line(what);
        assert!(
            line.contains("role=Button")
                && line.contains("focus=true")
                && line.contains("click=true"),
            "{what} cannot take the focus, keyboard users cannot reach it: {lines:?}"
        );
    }
    assert!(
        line("reachable-button").contains("Try again"),
        "reachable button lost its accessible name: {lines:?}"
    );
    // a disabled button stays out of the order, and a plain one never joins it
    for what in ["disabled-button", "plain-button"] {
        assert!(
            line(what).contains("role=Button") && line(what).contains("focus=false"),
            "{what} takes the focus, though Tab should pass it by: {lines:?}"
        );
    }
}

#[gpui::test]
async fn radio_names_the_option_it_marks(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Radio::new("quality-high", true)
            .name("High")
            .render(window, cx)
            .into_element();
        snapshot("named-radio", &element)
    });
    let lines = rendered(&lines, "named-radio");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"High\")")),
        "radio mark is announced as nothing but its state: {lines:?}"
    );
}

#[gpui::test]
async fn tab_button_reads_as_a_selected_tab(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Button::new("songs")
            .label("Songs")
            .tab()
            .selected(true)
            .render(window, cx)
            .into_element();
        snapshot("tab", &element)
    });
    let lines = rendered(&lines, "tab");
    assert!(
        lines.iter().any(|line| line.contains("role=Tab")),
        "tab button reads as a plain button, the tab list loses its shape: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("selected=Some(true)")),
        "tab button does not say which tab is chosen: {lines:?}"
    );
}

#[gpui::test]
async fn button_advertises_expanded_and_toggled_state(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Button::new("shuffle")
            .label("Shuffle")
            .toggled(true)
            .expanded(false)
            .render(window, cx)
            .into_element();
        snapshot("state-button", &element)
    });
    let lines = rendered(&lines, "state-button");
    assert!(
        lines.iter().any(|line| line.contains("toggled=Some(True)")),
        "toggle button does not say whether it is on: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("expanded=Some(false)")),
        "menu button does not say whether its menu is open: {lines:?}"
    );
}

#[gpui::test]
async fn screen_reader_click_reaches_an_enabled_button_only(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let mut button = |label: &str, disabled: bool| {
            let element = Button::new("find-another")
                .label("Find another")
                .reachable()
                .expanded(false)
                .disabled(disabled)
                .on_click(|_, _, _| {})
                .render(window, cx)
                .into_element();
            snapshot(label, &element)
        };
        [button("enabled", false), button("disabled", true)].join("\n")
    });
    let lines = rendered(&lines, "screen-reader-click");
    let lines: Vec<&str> = lines.iter().flat_map(|line| line.lines()).collect();
    let [enabled, disabled] = lines[..] else {
        panic!("expected one line per button: {lines:?}");
    };
    // the click a screen reader sends runs the button's own handler, wherever it is scrolled
    assert!(
        enabled.contains("role=Button") && enabled.contains("click=true"),
        "an enabled button offers no click to a screen reader: {enabled}"
    );
    assert!(
        disabled.contains("role=Button") && disabled.contains("click=false"),
        "a disabled button still offers a click to a screen reader: {disabled}"
    );
}

#[gpui::test]
async fn screen_reader_expands_and_collapses_a_button_that_opens_a_panel(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let mut button = |label: &str, open: bool, disabled: bool, hidden: bool| {
            let element = Button::new("find-another")
                .label("Find another")
                .reachable()
                .expanded(open)
                .disabled(disabled)
                .when(hidden, |button| button.hidden_until_hover("row", true))
                .on_click(|_, _, _| {})
                .render(window, cx)
                .into_element();
            snapshot(label, &element)
        };
        [
            button("closed", false, false, false),
            button("open", true, false, false),
            button("disabled", false, true, false),
            button("hidden", false, false, true),
        ]
        .join("\n")
    });
    let lines = rendered(&lines, "screen-reader-expand");
    let lines: Vec<&str> = lines.iter().flat_map(|line| line.lines()).collect();
    let [closed, open, disabled, hidden] = lines[..] else {
        panic!("expected one line per button: {lines:?}");
    };
    // UI Automation offers a button with an expanded state only its expand and collapse, never
    // its invoke, so each must run the click a pointer would
    for line in [closed, hidden] {
        assert!(
            line.contains("click=true")
                && line.contains("expand=true")
                && line.contains("collapse=false"),
            "a closed panel button cannot be expanded by a screen reader: {line}"
        );
    }
    assert!(
        open.contains("click=true")
            && open.contains("expand=false")
            && open.contains("collapse=true"),
        "an open panel button cannot be collapsed by a screen reader: {open}"
    );
    assert!(
        disabled.contains("expand=false") && disabled.contains("collapse=false"),
        "a disabled panel button still offers to expand: {disabled}"
    );
}

#[gpui::test]
async fn screen_reader_expands_and_collapses_a_hand_made_control(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |_, _| {
        let control = |label: &str, open: bool| {
            let element = div()
                .id("pins-toggle")
                .role(Role::Button)
                .aria_label("Pinned")
                .expands(open, |_, _, _| {})
                .into_element();
            snapshot(label, &element)
        };
        [control("closed", false), control("open", true)].join("\n")
    });
    let lines = rendered(&lines, "hand-made-expand");
    let lines: Vec<&str> = lines.iter().flat_map(|line| line.lines()).collect();
    let [closed, open] = lines[..] else {
        panic!("expected one line per control: {lines:?}");
    };
    // a div that only listens for a click loses its invoke on Windows once it says it is
    // expanded or collapsed, so the helper answers the expand or collapse that fits its state
    assert!(
        closed.contains("expanded=Some(false)")
            && closed.contains("click=true")
            && closed.contains("expand=true")
            && closed.contains("collapse=false"),
        "a closed hand-made control cannot be expanded by a screen reader: {closed}"
    );
    assert!(
        open.contains("expanded=Some(true)")
            && open.contains("click=true")
            && open.contains("expand=false")
            && open.contains("collapse=true"),
        "an open hand-made control cannot be collapsed by a screen reader: {open}"
    );
}

#[gpui::test]
async fn screen_reader_shows_and_hides_a_panel_beside_a_button(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let mut button = |label: &str, shown: bool| {
            let element = Button::new("sidebar-toggle")
                .icon("icons/panel-left-close.svg")
                .tooltip("play")
                .reveals(shown)
                .on_click(|_, _, _| {})
                .render(window, cx)
                .into_element();
            snapshot(label, &element)
        };
        [button("hidden", false), button("shown", true)].join("\n")
    });
    let lines = rendered(&lines, "reveals");
    let lines: Vec<&str> = lines.iter().flat_map(|line| line.lines()).collect();
    let [hidden, shown] = lines[..] else {
        panic!("expected one line per button: {lines:?}");
    };
    assert!(
        hidden.contains("name=Some(") && hidden.contains("expand=true"),
        "a sidebar toggle cannot show its sidebar from a screen reader: {hidden}"
    );
    assert!(
        shown.contains("name=Some(") && shown.contains("collapse=true"),
        "a sidebar toggle cannot hide its sidebar from a screen reader: {shown}"
    );
}

#[gpui::test]
async fn hover_hidden_button_stays_announced_and_clickable(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let mut heart = |label: &str, hidden: bool, disabled: bool| {
            let element = Button::new("favorite")
                .icon("icons/heart.svg")
                .tooltip("play")
                .hidden_until_hover("row", hidden)
                .disabled(disabled)
                .on_click(|_, _, _| {})
                .render(window, cx)
                .into_element();
            snapshot(label, &element)
        };
        [
            heart("hover-hidden", true, false),
            heart("hover-hidden", false, false),
            heart("hover-hidden-disabled", true, true),
        ]
        .join("\n")
    });
    let lines = rendered(&lines, "hover-hidden");
    let lines: Vec<&str> = lines.iter().flat_map(|line| line.lines()).collect();
    let [unsaved, saved, disabled] = lines[..] else {
        panic!("expected one line per hover-hidden button: {lines:?}");
    };
    // The root is the painted wrapper, the only node a screen reader can reach off hover.
    for line in [unsaved, saved] {
        assert!(
            line.contains("role=Button")
                && line.contains("name=Some")
                && line.contains("click=true"),
            "hover-hidden button reads as nothing or offers no click off hover: {line}"
        );
    }
    assert_eq!(
        unsaved, saved,
        "the announced node changes when the button stops hiding, so a screen reader loses it"
    );
    assert!(
        disabled.contains("role=Button") && disabled.contains("click=false"),
        "disabled hover-hidden button still offers a click: {disabled}"
    );
}

#[gpui::test]
async fn option_card_reads_as_a_named_radio(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = OptionCard::new("theme-dark")
            .label("Dark")
            .detail("Easy on the eyes")
            .selected(true)
            .on_click(|_, _, _| {})
            .render(window, cx)
            .into_element();
        snapshot("option-card", &element)
    });
    let lines = rendered(&lines, "option-card");
    assert!(
        lines.iter().any(|line| line.contains("role=RadioButton")),
        "option card exposes no Role::RadioButton, screen readers skip it: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"Dark\")")),
        "option card exposes no accessible name for its label: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("toggled=Some(True)")),
        "option card does not say which option is chosen: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("description=Some(\"Easy on the eyes\")")),
        "option card drops its detail line: {lines:?}"
    );
}

#[gpui::test]
async fn page_width_card_keeps_its_id_role_and_name(cx: &mut TestAppContext) {
    // The Appearance page builds its page width cards with a SharedString id, so this does too.
    let lines = open_probe(cx, |window, cx| {
        let element = OptionCard::new(gpui::SharedString::from("page-width-wide"))
            .label("Wide")
            .selected(true)
            .on_click(|_, _, _| {})
            .render(window, cx)
            .into_element();
        snapshot("page-width-card", &element)
    });
    let lines = rendered(&lines, "page-width-card");
    assert!(
        lines.iter().any(|line| line.contains("role=RadioButton")),
        "page width card exposes no Role::RadioButton, screen readers skip it: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("page-width-wide")),
        "page width card loses its stable id: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"Wide\")")),
        "page width card exposes no accessible name for its label: {lines:?}"
    );
}

#[gpui::test]
async fn grid_tile_under_the_keyboard_keeps_its_name_and_place(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Card::new(("library-playlist", 3usize), "Road trip")
            .said("Importing, 25 of 150 songs added")
            .tile(gpui::px(160.))
            .caret(true)
            .set_index(3)
            .press(|_, _, _| {})
            .render(window, cx)
            .into_element();
        let mut node = Node::new(element.a11y_role().unwrap_or(Role::Unknown));
        element.write_a11y_info(&mut node);
        format!(
            "{}\nposition={:?} size={:?}",
            snapshot("caret-card", &element),
            node.position_in_set(),
            node.size_of_set()
        )
    });
    let lines = rendered(&lines, "caret-card");
    let lines: Vec<&str> = lines.iter().flat_map(|line| line.lines()).collect();
    let [card, place] = lines[..] else {
        panic!("expected the card and its place: {lines:?}");
    };
    // the tile the arrow keys reach is what a screen reader reports, so it has to stay a named
    // button that opens on a click, with the import's progress in the name it reads first
    assert!(
        card.contains("role=Button") && card.contains("click=true"),
        "a grid tile under the keyboard is no button a screen reader can press: {card}"
    );
    assert!(
        card.contains("name=Some(\"Road trip, Importing, 25 of 150 songs added\")"),
        "a grid tile does not read what is said after its title: {card}"
    );
    // AccessKit counts from 0 and reads the size off the grid around the tile, so the fourth
    // tile carries 3 and no size of its own
    assert_eq!(place, "position=Some(3) size=None");
}

#[gpui::test]
async fn card_reads_its_description_and_choice(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Card::new("album", "Abbey Road")
            .description("The Beatles")
            .chosen(true)
            .press(|_, _, _| {})
            .render(window, cx)
            .into_element();
        snapshot("card", &element)
    });
    let lines = rendered(&lines, "card");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"Abbey Road\")")),
        "card exposes no accessible name for its title: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("description=Some(\"The Beatles\")")),
        "card drops what its meta line says: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("selected=Some(true)")),
        "card does not say it is the chosen one: {lines:?}"
    );
}

#[gpui::test]
async fn icon_button_with_trailing_tooltip_names_itself(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Button::new("nav-home")
            .icon("icons/house.svg")
            .tooltip_trailing("nav-home")
            .render(window, cx)
            .into_element();
        snapshot("rail-button", &element)
    });
    let lines = rendered(&lines, "rail-button");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("role=Button") && line.contains("name=Some")),
        "icon button with a tooltip beside it exposes no named Role::Button: {lines:?}"
    );
}

#[gpui::test]
async fn glance_card_keeps_its_title_as_name(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Card::new("album", "Abbey Road")
            .glance()
            .press(|_, _, _| {})
            .render(window, cx)
            .into_element();
        snapshot("glance-card", &element)
    });
    let lines = rendered(&lines, "glance-card");
    assert!(
        lines.iter().any(|line| {
            line.contains("role=Button")
                && line.contains("name=Some(\"Abbey Road\")")
                && line.contains("description=None")
        }),
        "a card showing only its cover loses its title for screen readers: {lines:?}"
    );
}

#[gpui::test]
async fn playing_glance_card_keeps_its_button_role_and_name(cx: &mut TestAppContext) {
    // `snapshot` inspects only the root element; `card::tests` verifies that glance mode omits
    // the nested cover play control.
    let lines = open_probe(cx, |window, cx| {
        let element = Card::new("album", "Abbey Road")
            .glance()
            .play(true, |_, _, _| {})
            .press(|_, _, _| {})
            .render(window, cx)
            .into_element();
        snapshot("glance-playing-card", &element)
    });
    let lines = rendered(&lines, "glance-playing-card");
    assert!(
        lines.iter().any(|line| {
            line.contains("role=Button")
                && line.contains("name=Some(\"Abbey Road\")")
                && line.contains("description=Some(\"Now playing\")")
                && line.contains("click=true")
        }),
        "a playing glance card loses its button role, title, playing state or click action: {lines:?}"
    );
}

#[gpui::test]
async fn playing_glance_card_keeps_caller_aria_description_with_playing_state(
    cx: &mut TestAppContext,
) {
    let lines = open_probe(cx, |window, cx| {
        let playing = Card::new("playlist", "Mix")
            .aria_description("Playlist")
            .glance()
            .play(true, |_, _, _| {})
            .press(|_, _, _| {})
            .render(window, cx)
            .into_element();
        let idle = Card::new("playlist", "Mix")
            .aria_description("Playlist")
            .glance()
            .play(false, |_, _, _| {})
            .press(|_, _, _| {})
            .render(window, cx)
            .into_element();
        let regular = Card::new("album", "Abbey Road")
            .aria_description("The Beatles")
            .play(true, |_, _, _| {})
            .press(|_, _, _| {})
            .render(window, cx)
            .into_element();
        [
            snapshot("glance-playing", &playing),
            snapshot("glance-idle", &idle),
            snapshot("regular-playing", &regular),
        ]
        .join("\n")
    });
    let lines = rendered(&lines, "glance-playing-description");
    let lines: Vec<&str> = lines.iter().flat_map(|line| line.lines()).collect();
    let [playing, idle, regular] = lines[..] else {
        panic!("expected one line per card variant: {lines:?}");
    };
    assert!(
        playing.contains("role=Button")
            && playing.contains("name=Some(\"Mix\")")
            && playing.contains("description=Some(\"Playlist, Now playing\")")
            && playing.contains("click=true"),
        "a playing glance card drops its caller description or playing state: {playing}"
    );
    assert!(
        idle.contains("role=Button")
            && idle.contains("name=Some(\"Mix\")")
            && idle.contains("description=Some(\"Playlist\")")
            && idle.contains("click=true"),
        "an idle glance card should not announce playing state: {idle}"
    );
    assert!(
        regular.contains("role=Button")
            && regular.contains("name=Some(\"Abbey Road\")")
            && regular.contains("description=Some(\"The Beatles\")")
            && regular.contains("click=true"),
        "a regular playing card should leave playing state to its cover play control: {regular}"
    );
}

#[gpui::test]
async fn scrubber_names_itself_and_steps(cx: &mut TestAppContext) {
    let state = ScrubberState::new("volume");
    let lines = open_probe(cx, move |window, cx| {
        let element = Scrubber::new(&state, 0.5)
            .name("Volume")
            .value("50%")
            .on_move(|_, _, _| {})
            .render(window, cx)
            .into_element();
        snapshot("named-scrubber", &element)
    });
    let lines = rendered(&lines, "named-scrubber");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"Volume\")")),
        "scrubber exposes no accessible name: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("text=Some(\"50%\")")),
        "scrubber reads a bare fraction instead of its value: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("step=true")),
        "scrubber cannot be stepped from a screen reader: {lines:?}"
    );
}

#[gpui::test]
async fn range_scrubber_groups_its_handles(cx: &mut TestAppContext) {
    let state = RangeState::new("year");
    let lines = open_probe(cx, move |window, cx| {
        let element = RangeScrubber::new(&state, (0.2, 0.8))
            .name("Year")
            .render(window, cx)
            .into_element();
        snapshot("range", &element)
    });
    let lines = rendered(&lines, "range");
    assert!(
        lines.iter().any(|line| line.contains("role=Group")),
        "range scrubber exposes no node around its handles: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"Year\")")),
        "range scrubber does not say what it narrows: {lines:?}"
    );
}

#[gpui::test]
async fn masked_input_reads_as_a_password_field(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let field = cx.new(|cx| Input::new("common-search", cx).masked());
        field.update(cx, |field, cx| {
            snapshot("masked-input", &field.render(window, cx).into_element())
        })
    });
    let lines = rendered(&lines, "masked-input");
    assert!(
        lines.iter().any(|line| line.contains("role=PasswordInput")),
        "masked input does not say it hides what is typed: {lines:?}"
    );
}

#[gpui::test]
async fn named_input_reads_its_hint_as_placeholder(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let field = cx.new(|cx| Input::new("common-search", cx).name("common-save"));
        field.update(cx, |field, cx| {
            snapshot("named-input", &field.render(window, cx).into_element())
        })
    });
    let lines = rendered(&lines, "named-input");
    assert!(
        lines.iter().any(|line| line.contains("placeholder=Some")),
        "named input drops its hint: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("name=None")),
        "named input exposes no accessible name: {lines:?}"
    );
}

#[gpui::test]
async fn spoken_heading_lists_among_headings(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Label::new("About")
            .title()
            .heading("about", 2)
            .render(window, cx)
            .into_element();
        snapshot("spoken-heading", &element)
    });
    let lines = rendered(&lines, "spoken-heading");
    assert!(
        lines.iter().any(|line| line.contains("role=Heading")),
        "spoken heading exposes no Role::Heading: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"About\")")),
        "spoken heading exposes no accessible name: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("level=Some(2)")),
        "spoken heading has no level: {lines:?}"
    );
}

#[gpui::test]
async fn spoken_eyebrow_reads_as_written(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Label::new("Pinned")
            .eyebrow()
            .spoken("pinned")
            .render(window, cx)
            .into_element();
        snapshot("spoken-eyebrow", &element)
    });
    let lines = rendered(&lines, "spoken-eyebrow");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"Pinned\")")),
        "spoken eyebrow is read in capitals or not at all: {lines:?}"
    );
}

#[gpui::test]
async fn spoken_vacant_names_itself_from_its_value(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Label::new("Nothing here yet")
            .vacant()
            .spoken("empty")
            .render(window, cx)
            .into_element();
        snapshot("spoken-vacant", &element)
    });
    let lines = rendered(&lines, "spoken-vacant");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"Nothing here yet\")")),
        "spoken vacancy is announced as nothing: {lines:?}"
    );
}

#[gpui::test]
async fn status_vacant_announces_itself(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Label::new("No matches")
            .vacant()
            .status("no-matches")
            .render(window, cx)
            .into_element();
        snapshot("status-vacant", &element)
    });
    let lines = rendered(&lines, "status-vacant");
    assert!(
        lines.iter().any(|line| line.contains("role=Status")),
        "status vacancy exposes no Role::Status, screen readers miss it: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("name=Some(\"No matches\")")),
        "status vacancy is announced as nothing: {lines:?}"
    );
}

#[gpui::test]
async fn silent_radio_stays_out_of_the_tree(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Radio::new("provider-radio", true)
            .silent()
            .render(window, cx)
            .into_element();
        snapshot("silent-radio", &element)
    });
    let lines = rendered(&lines, "silent-radio");
    assert!(
        lines.iter().all(|line| line.contains("NO NODE")),
        "a silent radio still adds a nameless radio button beside the row that names it: {lines:?}"
    );
}

#[gpui::test]
async fn silent_checkbox_stays_out_of_the_tree(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Checkbox::new("library-mark", true)
            .silent()
            .render(window, cx)
            .into_element();
        snapshot("silent-checkbox", &element)
    });
    let lines = rendered(&lines, "silent-checkbox");
    assert!(
        lines.iter().all(|line| line.contains("NO NODE")),
        "a silent checkbox still adds a nameless checkbox beside the row that names it: {lines:?}"
    );
}

#[gpui::test]
async fn glowed_row_keeps_its_role_and_name(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let fill = cx.global::<Theme>().secondary_hover;
        let element = div()
            .id("member")
            .role(Role::ListItem)
            .aria_label("Ada")
            .glowed(fill)
            .render(window, cx)
            .into_element();
        snapshot("glowed-row", &element)
    });
    let lines = rendered(&lines, "glowed-row");
    assert!(
        lines.iter().any(|line| line.contains("role=ListItem")),
        "a row that fades its hover drops out of the tree: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("name=Some(\"Ada\")")),
        "a row that fades its hover loses its name: {lines:?}"
    );
}

#[gpui::test]
async fn movable_row_keeps_its_role_name_and_place(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |_, _| {
        // the wiring a table row takes on when its rows can be dragged into a new order
        let element = div()
            .id(("row", 2_usize))
            .role(Role::Row)
            .aria_label("Ada")
            .set_index(2)
            .pin_from(Pin::new(PinKind::Song, "ada", "Ada"), Spot::new("rows", 2))
            .on_drag_move(|_: &gpui::DragMoveEvent<DraggedPin>, _, _| {})
            .on_drop(|_: &DraggedPin, _, _| {});
        let mut node = Node::new(Role::Row);
        element.write_a11y_info(&mut node);
        format!(
            "{} place={:?} of={:?}",
            snapshot("movable-row", &element),
            node.position_in_set(),
            node.size_of_set()
        )
    });
    let lines = rendered(&lines, "movable-row");
    assert!(
        lines.iter().any(|line| line.contains("role=Row")),
        "a row that can be dragged into a new order drops out of the tree: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("name=Some(\"Ada\")")),
        "a row that can be dragged into a new order loses its name: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("place=Some(2) of=None")),
        "a row that can be dragged into a new order loses its place in the list: {lines:?}"
    );
}

/// A button turned off with a reason announces it, so a screen reader hears why it cannot be
/// pressed the way a pointer reads it off the tooltip.
#[gpui::test]
async fn disabled_button_reads_its_reason_as_description(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |window, cx| {
        let element = Button::new("toggle-radio")
            .icon("icons/radio.svg")
            .tooltip("queue-radio")
            .disabled(true)
            .reason("Turn off repeat all first")
            .render(window, cx)
            .into_element();
        snapshot("held-button", &element)
    });
    let lines = rendered(&lines, "held-button");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("description=Some(\"Turn off repeat all first\")")),
        "a button turned off drops its reason, so why it is off goes unheard: {lines:?}"
    );
}

#[gpui::test]
async fn a_list_carries_its_count_and_each_item_its_index_from_zero(cx: &mut TestAppContext) {
    let lines = open_probe(cx, |_, _| {
        // AccessKit numbers an item from 0, and Windows and Linux add one and read the count off
        // the nearest node above the item, so twelve tiles read 1 to 12 of 12 only this way
        let list = div()
            .id("tiles")
            .role(Role::List)
            .aria_label("Playlists")
            .set_size(12);
        let place = |index: usize| {
            let item = div()
                .id(("tile", index))
                .role(Role::ListItem)
                .aria_label("Road trip")
                .set_index(index);
            let mut node = Node::new(Role::ListItem);
            item.write_a11y_info(&mut node);
            format!("{:?}/{:?}", node.position_in_set(), node.size_of_set())
        };
        let mut node = Node::new(Role::List);
        list.write_a11y_info(&mut node);
        format!(
            "list={:?} first={} last={}",
            node.size_of_set(),
            place(0),
            place(11)
        )
    });
    let lines = rendered(&lines, "set");
    assert_eq!(
        lines,
        ["list=Some(12) first=Some(0)/None last=Some(11)/None"],
        "a list and its items no longer place the items the way AccessKit counts them"
    );
}
