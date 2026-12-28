//! Places widgets side by side at their own width, and goes on in the next
//! line when one no longer fits. A `FlowBox` aligned to the start asks only
//! for the width of a single child: it then breaks lines that have room, and
//! draws them over what comes below.
use gtk4::prelude::WidgetExt as _;
use gtk4::{Widget, glib};

const SPACING: i32 = 8;

mod imp {
    use super::{SPACING, children, place, sizes};
    use gtk4::prelude::WidgetExt as _;
    use gtk4::subclass::prelude::*;
    use gtk4::{Allocation, Orientation, SizeRequestMode, Widget, glib};

    #[derive(Default)]
    pub struct Wrap;

    #[glib::object_subclass]
    impl ObjectSubclass for Wrap {
        const NAME: &'static str = "RyuguWrap";
        type Type = super::Wrap;
        type ParentType = gtk4::LayoutManager;
    }

    impl ObjectImpl for Wrap {}

    impl LayoutManagerImpl for Wrap {
        fn request_mode(&self, _widget: &Widget) -> SizeRequestMode {
            SizeRequestMode::HeightForWidth
        }

        fn measure(
            &self,
            widget: &Widget,
            orientation: Orientation,
            for_size: i32,
        ) -> (i32, i32, i32, i32) {
            let (min, natural) = if orientation == Orientation::Horizontal {
                let widths = children(widget).map(|child| child.measure(orientation, -1));
                widths.fold((0, -SPACING), |(min, all), (child_min, child, ..)| {
                    (min.max(child_min), all + SPACING + child)
                })
            } else {
                let width = if for_size < 0 { i32::MAX } else { for_size };
                let height = place(&sizes(widget, width), width).1;
                (height, height)
            };
            (min, natural.max(min), -1, -1)
        }

        fn allocate(&self, widget: &Widget, width: i32, _height: i32, _baseline: i32) {
            let sizes = sizes(widget, width);
            let (places, _) = place(&sizes, width);
            for ((child, (w, h)), (x, y)) in children(widget).zip(sizes).zip(places) {
                child.size_allocate(&Allocation::new(x, y, w, h), -1);
            }
        }
    }
}

glib::wrapper! {
    pub struct Wrap(ObjectSubclass<imp::Wrap>) @extends gtk4::LayoutManager;
}

impl Wrap {
    pub fn new() -> Self {
        glib::Object::new()
    }
}

fn children(widget: &Widget) -> impl Iterator<Item = Widget> + use<> {
    std::iter::successors(widget.first_child(), Widget::next_sibling).filter(Widget::should_layout)
}

/// The width and height each child gets in a line of `width`.
fn sizes(widget: &Widget, width: i32) -> Vec<(i32, i32)> {
    children(widget)
        .map(|child| {
            let (min, natural, ..) = child.measure(gtk4::Orientation::Horizontal, -1);
            let w = natural.min(width).max(min);
            (w, child.measure(gtk4::Orientation::Vertical, w).1)
        })
        .collect()
}

/// Where each of `sizes` goes in lines of `width`, and the height of all.
fn place(sizes: &[(i32, i32)], width: i32) -> (Vec<(i32, i32)>, i32) {
    let (mut x, mut y, mut line) = (0, 0, 0);
    let places = sizes
        .iter()
        .map(|&(w, h)| {
            if x > 0 && w > width - x {
                (x, y, line) = (0, y + line + SPACING, 0);
            }
            let at = (x, y);
            x += w + SPACING;
            line = line.max(h);
            at
        })
        .collect();
    (places, y + line)
}

#[test]
fn a_line_breaks_only_when_it_is_full() {
    let sizes = [(100, 30), (100, 40), (50, 30)];
    assert_eq!(place(&sizes, 266), (vec![(0, 0), (108, 0), (216, 0)], 40));
    assert_eq!(place(&sizes, 265), (vec![(0, 0), (108, 0), (0, 48)], 78));
    assert_eq!(
        place(&sizes, 80),
        (vec![(0, 0), (0, 38), (0, 86)], 116),
        "each on its own line, however narrow"
    );
    assert_eq!(place(&[], 80), (vec![], 0));
}
