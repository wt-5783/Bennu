use std::time::{Duration, Instant};

use iced::advanced::clipboard;
use iced::advanced::layout::{self, Limits};
use iced::advanced::widget::Tree;
use iced::widget::{button, column, mouse_area, scrollable, slider, Space, Stack};
use iced::{mouse, touch, window, Element, Event, Length, Point, Rectangle, Size};

use super::*;
use crate::smooth_scroll::smooth_scroll;

#[derive(Debug, Clone, PartialEq)]
enum TestMsg {
    Tapped,
    Pressed,
    Released,
    Dismissed,
    Slider(f32),
    Back,
    Forward,
    Zoomed(mouse::ScrollDelta),
}

struct Harness {
    element: Element<'static, TestMsg, iced::Theme, ()>,
    tree: Tree,
    node: layout::Node,
    pointer: PointerPosition,
}

impl Harness {
    fn new(element: Element<'static, TestMsg, iced::Theme, ()>, size: Size) -> Self {
        let pointer = PointerPosition::default();
        let mut wrapped = touch_surface(
            element,
            Some(pointer.clone()),
            Some(TouchNavigation {
                back: TestMsg::Back,
                forward: TestMsg::Forward,
            }),
        );
        let mut tree = Tree::new(&wrapped);
        let node = wrapped
            .as_widget_mut()
            .layout(&mut tree, &(), &Limits::new(Size::ZERO, size));
        Self {
            element: wrapped,
            tree,
            node,
            pointer,
        }
    }

    fn send(&mut self, event: Event, cursor: mouse::Cursor) -> (Vec<TestMsg>, bool, window::RedrawRequest) {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        let size = self.node.size();
        self.element.as_widget_mut().update(
            &mut self.tree,
            &event,
            Layout::new(&self.node),
            cursor,
            &(),
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::new(Point::ORIGIN, size),
        );
        let captured = shell.is_event_captured();
        let redraw = shell.redraw_request();
        (messages, captured, redraw)
    }

    fn scrollable_offset(&mut self) -> Vector {
        struct Read(Option<Vector>);
        impl Operation for Read {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                if self.0.is_none() {
                    operate(self);
                }
            }
            fn scrollable(
                &mut self,
                _id: Option<&widget::Id>,
                _bounds: Rectangle,
                _content_bounds: Rectangle,
                translation: Vector,
                _state: &mut dyn Scrollable,
            ) {
                self.0.get_or_insert(translation);
            }
        }
        let mut read = Read(None);
        self.element.as_widget_mut().operate(
            &mut self.tree,
            Layout::new(&self.node),
            &(),
            &mut read,
        );
        read.0.unwrap_or(Vector::ZERO)
    }
}

#[test]
fn tap_within_slop_replays_press_and_release_and_updates_pointer() {
    let btn = button(Space::new().width(80.0).height(40.0)).on_press(TestMsg::Tapped);
    let mut harness = Harness::new(btn.into(), Size::new(200.0, 200.0));

    let p = Point::new(40.0, 20.0);
    let (msgs, captured, _) = harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: p,
        }),
        mouse::Cursor::Available(p),
    );
    assert!(msgs.is_empty());
    assert!(captured);

    // 微小抖动（<= TOUCH_SLOP）仍算轻点。
    let p_jitter = Point::new(43.0, 22.0);
    let (msgs, _, _) = harness.send(
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(1),
            position: p_jitter,
        }),
        mouse::Cursor::Available(p_jitter),
    );
    assert!(msgs.is_empty());

    let (msgs, captured, _) = harness.send(
        Event::Touch(touch::Event::FingerLifted {
            id: touch::Finger(1),
            position: p_jitter,
        }),
        mouse::Cursor::Available(p_jitter),
    );
    assert_eq!(msgs, vec![TestMsg::Tapped]);
    assert!(captured);
    assert_eq!(harness.pointer.get(), Some(p));
}

#[test]
fn dragging_inside_smooth_scrollable_scrolls_and_never_triggers_tap() {
    let scroll = smooth_scroll(SmoothScrollAxis::Vertical);
    let content = column![
        button(Space::new().width(100.0).height(60.0)).on_press(TestMsg::Tapped),
        Space::new().width(100.0).height(1000.0),
    ];
    let list = scroll.drive(scrollable(scroll.capture(content)).height(100.0));
    let mut harness = Harness::new(list, Size::new(200.0, 100.0));

    let start = Point::new(50.0, 30.0);
    harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: start,
        }),
        mouse::Cursor::Available(start),
    );
    let moved = Point::new(50.0, 10.0);
    let (msgs, captured, _) = harness.send(
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(1),
            position: moved,
        }),
        mouse::Cursor::Available(moved),
    );
    assert!(msgs.is_empty());
    assert!(captured);
    assert!(harness.scrollable_offset().y > 0.0);

    let (msgs, _, _) = harness.send(
        Event::Touch(touch::Event::FingerLifted {
            id: touch::Finger(1),
            position: moved,
        }),
        mouse::Cursor::Available(moved),
    );
    assert!(msgs.is_empty());
}

#[test]
fn dragging_inside_plain_scrollable_also_scrolls_smoothly() {
    let plain = scrollable(Space::new().width(100.0).height(1000.0)).height(100.0);
    let mut harness = Harness::new(plain.into(), Size::new(200.0, 100.0));

    let start = Point::new(50.0, 50.0);
    harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: start,
        }),
        mouse::Cursor::Available(start),
    );
    let moved = Point::new(50.0, 20.0);
    harness.send(
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(1),
            position: moved,
        }),
        mouse::Cursor::Available(moved),
    );
    assert!(harness.scrollable_offset().y > 0.0);
}

#[test]
fn direct_touch_slider_drags_immediately_inside_scrollable() {
    let scroll = smooth_scroll(SmoothScrollAxis::Vertical);
    let s = direct_touch(slider(0.0..=100.0, 0.0, TestMsg::Slider).width(100.0));
    let list = scroll.drive(
        scrollable(scroll.capture(column![s, Space::new().height(500.0)])).height(100.0),
    );
    let mut harness = Harness::new(list, Size::new(200.0, 100.0));

    let start = Point::new(10.0, 10.0);
    let (msgs, _, _) = harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: start,
        }),
        mouse::Cursor::Available(start),
    );
    let dragged = Point::new(60.0, 10.0);
    let (msgs2, _, _) = harness.send(
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(1),
            position: dragged,
        }),
        mouse::Cursor::Available(dragged),
    );
    assert!(!msgs.is_empty() || !msgs2.is_empty());
    assert_eq!(harness.scrollable_offset().y, 0.0);
}

#[test]
fn two_finger_swipe_navigates_back_and_forward() {
    let mut harness = Harness::new(Space::new().width(200.0).height(200.0).into(), Size::new(200.0, 200.0));

    harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: Point::new(40.0, 100.0),
        }),
        mouse::Cursor::Available(Point::new(40.0, 100.0)),
    );
    harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(2),
            position: Point::new(80.0, 100.0),
        }),
        mouse::Cursor::Available(Point::new(80.0, 100.0)),
    );
    let (msgs, _, _) = harness.send(
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(1),
            position: Point::new(140.0, 100.0),
        }),
        mouse::Cursor::Available(Point::new(140.0, 100.0)),
    );
    let (msgs2, _, _) = harness.send(
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(2),
            position: Point::new(180.0, 100.0),
        }),
        mouse::Cursor::Available(Point::new(180.0, 100.0)),
    );
    let all: Vec<_> = msgs.into_iter().chain(msgs2).collect();
    assert_eq!(all, vec![TestMsg::Back]);
}

#[test]
fn two_finger_pinch_synthesizes_ctrl_wheel_to_smooth_scroll() {
    let scroll = smooth_scroll(SmoothScrollAxis::Vertical).on_ctrl_wheel(TestMsg::Zoomed);
    let list = scroll.drive(
        scrollable(scroll.capture(Space::new().width(200.0).height(800.0))).height(200.0),
    );
    let mut harness = Harness::new(list, Size::new(200.0, 200.0));

    harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: Point::new(80.0, 100.0),
        }),
        mouse::Cursor::Available(Point::new(80.0, 100.0)),
    );
    harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(2),
            position: Point::new(120.0, 100.0),
        }),
        mouse::Cursor::Available(Point::new(120.0, 100.0)),
    );
    let (msgs, _, _) = harness.send(
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(2),
            position: Point::new(160.0, 100.0),
        }),
        mouse::Cursor::Available(Point::new(160.0, 100.0)),
    );
    assert!(
        msgs.iter().any(|msg| matches!(msg, TestMsg::Zoomed(_))),
        "expected pinch to emit Ctrl+Wheel Zoomed message, got {msgs:?}"
    );
}

#[test]
fn nested_horizontal_scrollable_inside_vertical_scrollable_claims_horizontal_swipe() {
    let outer_scroll = smooth_scroll(SmoothScrollAxis::Vertical);
    let inner_scroll = smooth_scroll(SmoothScrollAxis::Horizontal);
    let inner = inner_scroll.drive(
        scrollable(inner_scroll.capture(Space::new().width(600.0).height(60.0)))
            .direction(scrollable::Direction::Horizontal(scrollable::Scrollbar::default()))
            .width(200.0)
            .height(60.0),
    );
    let outer = outer_scroll.drive(
        scrollable(outer_scroll.capture(column![inner, Space::new().height(800.0)]))
            .width(200.0)
            .height(200.0),
    );
    let mut harness = Harness::new(outer, Size::new(200.0, 200.0));

    harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: Point::new(100.0, 30.0),
        }),
        mouse::Cursor::Available(Point::new(100.0, 30.0)),
    );
    harness.send(
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(1),
            position: Point::new(50.0, 32.0),
        }),
        mouse::Cursor::Available(Point::new(50.0, 32.0)),
    );
    // 外层竖向没动（横滑被内层认领）。
    assert_eq!(harness.scrollable_offset().y, 0.0);
}

#[test]
fn long_press_triggers_right_click_without_tap() {
    struct RightPressDetector;
    impl Widget<TestMsg, iced::Theme, ()> for RightPressDetector {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Fill, Length::Fill)
        }
        fn layout(&mut self, _: &mut Tree, _: &(), limits: &Limits) -> layout::Node {
            layout::Node::new(limits.max())
        }
        fn update(
            &mut self,
            _: &mut Tree,
            event: &Event,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &(),
            _: &mut dyn Clipboard,
            shell: &mut Shell<'_, TestMsg>,
            _: &Rectangle,
        ) {
            if let Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) = event {
                shell.publish(TestMsg::Back);
                shell.capture_event();
            }
        }
        fn draw(&self, _: &Tree, _: &mut (), _: &iced::Theme, _: &renderer::Style, _: Layout<'_>, _: mouse::Cursor, _: &Rectangle) {}
    }

    let mut harness = Harness::new(Element::new(RightPressDetector), Size::new(200.0, 200.0));
    let p = Point::new(50.0, 50.0);
    harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: p,
        }),
        mouse::Cursor::Available(p),
    );

    // 模拟已超过 LONG_PRESS_DURATION。
    let later = Instant::now() + LONG_PRESS_DURATION + Duration::from_millis(20);
    let (msgs, _, _) = harness.send(
        Event::Window(window::Event::RedrawRequested(later)),
        mouse::Cursor::Available(p),
    );
    assert_eq!(msgs, vec![TestMsg::Back]);
}

#[test]
fn stack_top_direct_touch_wins_over_bottom_scrollable() {
    let scroll = smooth_scroll(SmoothScrollAxis::Vertical);
    let bottom = scroll.drive(
        scrollable(scroll.capture(Space::new().width(200.0).height(800.0))).height(200.0),
    );
    let top = direct_touch(slider(0.0..=100.0, 0.0, TestMsg::Slider).width(200.0));
    let stacked = Stack::with_children([bottom, top]);
    let mut harness = Harness::new(stacked.into(), Size::new(200.0, 200.0));

    let p = Point::new(10.0, 10.0);
    harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: p,
        }),
        mouse::Cursor::Available(p),
    );
    let (msgs, _, _) = harness.send(
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(1),
            position: Point::new(90.0, 10.0),
        }),
        mouse::Cursor::Available(Point::new(90.0, 10.0)),
    );
    assert!(!msgs.is_empty());
    assert_eq!(harness.scrollable_offset().y, 0.0);
}

#[test]
fn tap_on_mouse_area_preserves_uncaptured_release_status() {
    let area = mouse_area(Space::new().width(100.0).height(100.0))
        .on_press(TestMsg::Pressed)
        .on_release(TestMsg::Released);
    let mut harness = Harness::new(area.into(), Size::new(200.0, 200.0));

    let p = Point::new(40.0, 40.0);
    let (_, pressed_captured, _) = harness.send(
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: p,
        }),
        mouse::Cursor::Available(p),
    );
    assert!(pressed_captured);

    let (msgs, lifted_captured, _) = harness.send(
        Event::Touch(touch::Event::FingerLifted {
            id: touch::Finger(1),
            position: p,
        }),
        mouse::Cursor::Available(p),
    );
    assert_eq!(msgs, vec![TestMsg::Pressed, TestMsg::Released]);
    assert!(
        !lifted_captured,
        "mouse_area 不截获 ButtonReleased，轻点抬起应保持 Ignored 以匹配窗口级释放语义"
    );
}

#[test]
fn overlay_tap_clicks_popup_item_and_outside_tap_dismisses() {
    use iced::advanced::layout::Node;
    use iced::advanced::{overlay, renderer, Widget};

    struct PopupWidget {
        open: bool,
        popup: Element<'static, TestMsg, iced::Theme, ()>,
    }

    struct PopupOverlay<'a> {
        popup: &'a mut Element<'static, TestMsg, iced::Theme, ()>,
        state: &'a mut Tree,
    }

    impl overlay::Overlay<TestMsg, iced::Theme, ()> for PopupOverlay<'_> {
        fn layout(&mut self, renderer: &(), bounds: Size) -> Node {
            self.popup
                .as_widget_mut()
                .layout(self.state, renderer, &Limits::new(Size::ZERO, bounds))
                .move_to(Point::new(40.0, 40.0))
        }

        fn draw(
            &self,
            _: &mut (),
            _: &iced::Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
        ) {
        }

        fn update(
            &mut self,
            event: &Event,
            layout: Layout<'_>,
            cursor: mouse::Cursor,
            renderer: &(),
            clipboard: &mut dyn clipboard::Clipboard,
            shell: &mut Shell<'_, TestMsg>,
        ) {
            let bounds = layout.bounds();
            let outside_press = match event {
                Event::Mouse(mouse::Event::ButtonPressed(_)) => {
                    cursor.position().is_some_and(|p| !bounds.contains(p))
                }
                Event::Touch(touch::Event::FingerPressed { position, .. }) => {
                    !bounds.contains(*position)
                }
                _ => false,
            };
            if outside_press {
                shell.publish(TestMsg::Dismissed);
                shell.capture_event();
                return;
            }
            self.popup.as_widget_mut().update(
                self.state, event, layout, cursor, renderer, clipboard, shell, &bounds,
            );
        }
    }

    impl Widget<TestMsg, iced::Theme, ()> for PopupWidget {
        fn children(&self) -> Vec<Tree> {
            vec![Tree::new(&self.popup)]
        }

        fn diff(&self, tree: &mut Tree) {
            tree.diff_children(std::slice::from_ref(&self.popup));
        }

        fn size(&self) -> Size<Length> {
            Size::new(Length::Fill, Length::Fill)
        }

        fn layout(&mut self, _: &mut Tree, _: &(), limits: &Limits) -> Node {
            Node::new(limits.max())
        }

        fn draw(
            &self,
            _: &Tree,
            _: &mut (),
            _: &iced::Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }

        fn overlay<'b>(
            &'b mut self,
            tree: &'b mut Tree,
            _: Layout<'b>,
            _: &(),
            _: &Rectangle,
            _: Vector,
        ) -> Option<overlay::Element<'b, TestMsg, iced::Theme, ()>> {
            self.open.then(|| {
                overlay::Element::new(Box::new(PopupOverlay {
                    popup: &mut self.popup,
                    state: &mut tree.children[0],
                }))
            })
        }
    }

    let popup_item = mouse_area(Space::new().width(80.0).height(40.0))
        .on_press(TestMsg::Pressed)
        .on_release(TestMsg::Released);
    let mut harness = Harness::new(
        Element::new(PopupWidget {
            open: true,
            popup: popup_item.into(),
        }),
        Size::new(200.0, 200.0),
    );
    let mut overlay = harness
        .element
        .as_widget_mut()
        .overlay(
            &mut harness.tree,
            Layout::new(&harness.node),
            &(),
            &Rectangle::new(Point::ORIGIN, Size::new(200.0, 200.0)),
            Vector::ZERO,
        )
        .expect("overlay should exist");
    let overlay_node = overlay
        .as_overlay_mut()
        .layout(&(), Size::new(200.0, 200.0));

    // 点在浮层内：立即触发 Pressed，抬起触发 Released。
    let inside = Point::new(60.0, 55.0);
    let mut msgs = Vec::new();
    let mut shell = Shell::new(&mut msgs);
    overlay.as_overlay_mut().update(
        &Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: inside,
        }),
        Layout::new(&overlay_node),
        mouse::Cursor::Available(inside),
        &(),
        &mut clipboard::Null,
        &mut shell,
    );
    assert!(shell.is_event_captured());
    assert_eq!(msgs, vec![TestMsg::Pressed]);

    let mut msgs = Vec::new();
    let mut shell = Shell::new(&mut msgs);
    overlay.as_overlay_mut().update(
        &Event::Touch(touch::Event::FingerLifted {
            id: touch::Finger(1),
            position: inside,
        }),
        Layout::new(&overlay_node),
        mouse::Cursor::Available(inside),
        &(),
        &mut clipboard::Null,
        &mut shell,
    );
    assert_eq!(msgs, vec![TestMsg::Released]);

    // 点在浮层外：触发 Dismissed。
    let outside = Point::new(10.0, 10.0);
    let mut msgs = Vec::new();
    let mut shell = Shell::new(&mut msgs);
    overlay.as_overlay_mut().update(
        &Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(2),
            position: outside,
        }),
        Layout::new(&overlay_node),
        mouse::Cursor::Available(outside),
        &(),
        &mut clipboard::Null,
        &mut shell,
    );
    assert!(shell.is_event_captured());
    assert_eq!(msgs, vec![TestMsg::Dismissed]);
}
