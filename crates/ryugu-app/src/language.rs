//! The display language is local to this GTK client. Only application-owned
//! text goes through these macros, never worker output or protocol keys.
use gtk4::prelude::*;
use std::cell::{Cell, RefCell};

type Binding = Box<dyn Fn() -> bool>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    Japanese,
    English,
}

thread_local! {
    static BINDINGS: RefCell<Vec<Binding>> = const { RefCell::new(Vec::new()) };
    static ACTIVE: Cell<Language> = const { Cell::new(Language::Japanese) };
}

impl Language {
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some("en") => Self::English,
            _ => Self::Japanese,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Japanese => "ja",
            Self::English => "en",
        }
    }

    pub fn activate(self) {
        ACTIVE.set(self);
        BINDINGS.with_borrow_mut(|bindings| bindings.retain(|refresh| refresh()));
    }
}

pub fn english() -> bool {
    ACTIVE.get() == Language::English
}

macro_rules! tr {
    ($ja:literal, $en:literal $(,)?) => {
        if $crate::language::english() {
            $en
        } else {
            $ja
        }
    };
}

// Rust checks placeholders in both translations at compile time.
macro_rules! tr_format {
    ($ja:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        if $crate::language::english() {
            format!($en $(, $arg)*)
        } else {
            format!($ja $(, $arg)*)
        }
    };
}

// Only the persistent shell needs bindings. Snapshot-driven lists and
// dialogs resolve their labels when rendered.
pub fn bind<T: IsA<gtk4::glib::Object>>(object: &T, update: impl Fn(&T) + 'static) {
    update(object);
    let weak = object.downgrade();
    BINDINGS.with_borrow_mut(|bindings| {
        bindings.push(Box::new(move || {
            let Some(object) = weak.upgrade() else {
                return false;
            };
            update(&object);
            true
        }));
    });
}

pub fn tab(ja: &'static str, en: &'static str) -> gtk4::Label {
    let label = gtk4::Label::new(None);
    bind(&label, move |l| l.set_text(if english() { en } else { ja }));
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_language_round_trips_and_old_settings_use_japanese() {
        for lang in [Language::Japanese, Language::English] {
            assert_eq!(Language::parse(Some(lang.key())), lang);
        }
        assert_eq!(Language::parse(None), Language::Japanese);
        assert_eq!(Language::parse(Some("invalid")), Language::Japanese);
    }

    #[test]
    fn existing_bindings_and_new_messages_follow_the_same_language() {
        let model = gtk4::gio::Menu::new();
        bind(&model, |m| {
            m.remove_all();
            m.append(Some(tr!("設定", "Settings")), None);
        });
        let title = || {
            model
                .item_attribute_value(0, "label", None)
                .unwrap()
                .get::<String>()
                .unwrap()
        };
        let content = "今日 / Today";
        Language::English.activate();
        assert_eq!(title(), "Settings");
        assert_eq!(
            tr_format!("結果　{content}", "Result: {content}"),
            "Result: 今日 / Today"
        );
        Language::Japanese.activate();
        assert_eq!(title(), "設定");
        assert_eq!(model.n_items(), 1);
    }
}
