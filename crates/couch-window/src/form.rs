//! Keep native controls alive while the controller poll or a status message
//! changes a few values. Replace the view tree only for structural changes.
use super::*;

#[derive(Debug, PartialEq)]
enum Item {
    Panel(u32),
    Text {
        value: String,
        size: f64,
        weight: f64,
        rgb: u32,
    },
    Button {
        title: String,
        tag: isize,
        primary: bool,
        enabled: bool,
    },
}
#[derive(Debug, PartialEq)]
pub struct Field {
    frame: [f64; 4],
    item: Item,
    spoken: Option<String>,
}
impl Field {
    /// Provide context for repeated actions, such as the player being edited.
    pub fn named(&mut self, name: impl Into<String>) {
        self.spoken = Some(name.into());
    }
    fn compatible(&self, other: &Self) -> bool {
        if self.frame != other.frame {
            return false;
        }
        use Item::*;
        match (&self.item, &other.item) {
            (
                Button {
                    tag: a, primary: p, ..
                },
                Button {
                    tag: b, primary: q, ..
                },
            ) => a == b && p == q,
            (
                Text {
                    size: a, weight: p, ..
                },
                Text {
                    size: b, weight: q, ..
                },
            ) => a == b && p == q,
            (Panel(_), Panel(_)) => true,
            _ => false,
        }
    }
}
#[derive(Default)]
pub struct Form(Vec<Field>);
impl Form {
    fn field(&mut self, frame: [f64; 4], item: Item) -> &mut Field {
        self.0.push(Field {
            frame,
            item,
            spoken: None,
        });
        self.0.last_mut().unwrap()
    }
    pub fn panel(&mut self, frame: [f64; 4], rgb: u32) {
        self.field(frame, Item::Panel(rgb));
    }
    pub fn label(
        &mut self,
        frame: [f64; 4],
        value: &str,
        size: f64,
        weight: f64,
        rgb: u32,
    ) -> &mut Field {
        self.field(
            frame,
            Item::Text {
                value: value.into(),
                size,
                weight,
                rgb,
            },
        )
    }
    pub fn button(
        &mut self,
        frame: [f64; 4],
        title: &str,
        tag: isize,
        primary: bool,
        enabled: bool,
    ) -> &mut Field {
        self.field(
            frame,
            Item::Button {
                title: title.into(),
                tag,
                primary,
                enabled,
            },
        )
    }
    fn compatible(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && self.0.iter().zip(&other.0).all(|(a, b)| a.compatible(b))
    }
    fn edited<'a>(&'a self, prior: &'a Self) -> impl Iterator<Item = (usize, &'a Field)> {
        self.0
            .iter()
            .enumerate()
            .filter(|(i, next)| prior.0.get(*i) != Some(next))
    }
    fn button_index(&self, tag: isize) -> Option<usize> {
        self.0.iter().position(|field| {
            matches!(&field.item,
            Item::Button{tag:t,enabled:true,..} if *t==tag)
        })
    }
}

enum Widget {
    Panel(Retained<NSBox>),
    Text(Retained<NSTextField>),
    Button(Retained<NSButton>),
}
impl Widget {
    fn make(d: &Desktop, parent: &NSView, field: &Field) -> Self {
        let frame = field.frame;
        let w = match &field.item {
            Item::Panel(rgb) => Self::Panel(d.panel(parent, frame, *rgb)),
            Item::Text {
                value,
                size,
                weight,
                rgb,
            } => Self::Text(d.label(parent, frame, value, *size, *weight, *rgb)),
            Item::Button {
                title,
                tag,
                primary,
                enabled,
            } => Self::Button(d.button(parent, frame, title, *tag, *primary, *enabled)),
        };
        if field.spoken.is_some() {
            w.accessibility(field);
        }
        w
    }
    fn accessibility(&self, field: &Field) {
        let label = field.spoken.as_deref().map(text);
        match self {
            Self::Button(b) => b.setAccessibilityLabel(label.as_deref()),
            Self::Text(t) => t.setAccessibilityLabel(label.as_deref()),
            Self::Panel(_) => {}
        }
    }
    fn update(&self, field: &Field, prior: &Field) {
        match (self, &field.item, &prior.item) {
            (Self::Panel(p), Item::Panel(rgb), _) => p.setFillColor(&color(*rgb)),
            (
                Self::Text(t),
                Item::Text { value, rgb, .. },
                Item::Text {
                    value: old,
                    rgb: old_color,
                    ..
                },
            ) => {
                if value != old {
                    t.setStringValue(&text(value));
                }
                if rgb != old_color {
                    t.setTextColor(Some(&color(*rgb)));
                }
            }
            (
                Self::Button(b),
                Item::Button { title, enabled, .. },
                Item::Button {
                    title: old,
                    enabled: was,
                    ..
                },
            ) => {
                if title != old {
                    b.setTitle(&text(title));
                }
                if enabled != was {
                    b.setEnabled(*enabled);
                }
            }
            _ => unreachable!("only matching native controls can be updated"),
        }
        if field.spoken != prior.spoken {
            self.accessibility(field);
        }
    }
}
pub(super) struct Shown {
    form: Form,
    widgets: Vec<Widget>,
}
impl Desktop {
    pub(super) fn focused_action(&self) -> Option<isize> {
        let focus = self.window.firstResponder()?.downcast::<NSButton>().ok()?;
        let tag = focus.tag();
        let shown = self.shown.borrow();
        let state = shown.as_ref()?;
        let index = state.form.button_index(tag)?;
        match &state.widgets[index] {
            Widget::Button(b) if std::ptr::eq(&**b, &*focus) => Some(tag),
            _ => None,
        }
    }

    pub fn display(&self, form: Form) {
        if let Some(prior) = self.shown.borrow_mut().as_mut()
            && form.compatible(&prior.form)
        {
            for (index, next) in form.edited(&prior.form) {
                prior.widgets[index].update(next, &prior.form.0[index]);
            }
            prior.form = form;
            return;
        }
        let focus = self.focused_action().and_then(|tag| form.button_index(tag));
        let view = self.root();
        let widgets: Vec<_> = form
            .0
            .iter()
            .map(|f| Widget::make(self, &view, f))
            .collect();
        self.attach(&view);
        self.window.recalculateKeyViewLoop();
        if let Some(index) = focus
            && let Widget::Button(b) = &widgets[index]
        {
            self.window.makeFirstResponder(Some(b));
        }
        *self.shown.borrow_mut() = Some(Shown { form, widgets });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn card(title: &str, main: isize, enabled: bool) -> Form {
        let mut v = Form::default();
        v.panel([0., 0., 200., 100.], PANEL);
        v.label([0., 0., 160., 25.], title, 14., 0., INK);
        v.button([12., 25., 60., 30.], "Test", main, false, enabled)
            .named("Test player one");
        v.button([80., 25., 60., 30.], "Edit", 20, false, true);
        v
    }
    #[test]
    fn one_button_event_only_changes_the_feedback_label() {
        let a = card("Ready", 50, true);
        let b = card("A", 50, true);
        assert!(b.compatible(&a));
        assert_eq!(b.edited(&a).map(|(i, _)| i).collect::<Vec<_>>(), [1]);
        assert_eq!(b.edited(&b).count(), 0);
        assert_eq!(b.button_index(50), Some(2));
    }
    #[test]
    fn keyboard_focus_follows_the_enabled_action_instead_of_its_location() {
        let a = card("Ready", 50, true);
        let mut b = card("Ready", 51, true);
        assert!(!b.compatible(&a));
        assert_eq!(b.button_index(50), None);
        b.0.remove(1);
        assert_eq!(b.button_index(20), Some(2));
        assert!(!b.compatible(&a));
        let disabled = card("Busy", 50, false);
        assert!(disabled.compatible(&a));
        assert_eq!(disabled.button_index(50), None);
    }
    #[test]
    fn voiceover_and_button_status_can_change_without_replacing_the_card() {
        let a = card("Ready", 50, true);
        let mut b = card("Ready", 50, false);
        b.0[2].named("Test player two");
        assert!(b.compatible(&a));
        assert_eq!(b.edited(&a).map(|(i, _)| i).collect::<Vec<_>>(), [2]);
        b.0[0].frame[0] = 4.;
        assert!(!b.compatible(&a));
    }
}
