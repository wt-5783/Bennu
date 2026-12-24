//! 顶栏空白处的拖动面：按下发拖动消息，第二次快速按下发最大化切换消息。
//!
//! 它垫在顶栏最底层，上面的按钮、标题自己处理事件；落到这里的按下就是空白处。侧栏列表
//! 下面剩下的空白也是它（[`super::window_handle`]）。
//! 每次按下只发一条消息：iced 的 `mouse_area` 在双击时会先发 `on_press` 再发
//! `on_double_click`，拖动和最大化会同时触发。

use std::time::{Duration, Instant};

use iced::advanced::{layout, mouse, renderer, widget, Clipboard, Layout, Shell, Widget};
use iced::{touch, Element, Event, Length, Point, Rectangle, Size};

const TOUCH_DOUBLE_TAP_DISTANCE: f32 = 24.0;
const TOUCH_DOUBLE_TAP_INTERVAL: Duration = Duration::from_millis(400);

pub(super) fn title_drag_surface<'a, Message: Clone + 'a>(
    height: Length,
    drag: Message,
    double_click: Message,
) -> Element<'a, Message> {
    Element::new(TitleDragSurface {
        height,
        drag,
        double_click,
    })
}

struct TitleDragSurface<Message> {
    height: Length,
    drag: Message,
    double_click: Message,
}

#[derive(Default)]
struct PreviousClick {
    mouse: Option<mouse::Click>,
    touch: Option<(Point, Instant)>,
}

/// 触屏两次轻点在 24px / 400ms 内算双击最大化，第三次重新算拖动。
fn touch_title_press(
    position: Point,
    now: Instant,
    previous: Option<(Point, Instant)>,
) -> (TitlePress, Option<(Point, Instant)>) {
    let is_double = previous.is_some_and(|(prev_pos, prev_at)| {
        now.saturating_duration_since(prev_at) <= TOUCH_DOUBLE_TAP_INTERVAL
            && position.distance(prev_pos) <= TOUCH_DOUBLE_TAP_DISTANCE
    });
    if is_double {
        (TitlePress::ToggleMaximize, None)
    } else {
        (TitlePress::Drag, Some((position, now)))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TitlePress {
    Drag,
    ToggleMaximize,
}

/// 这次按下是拖动还是最大化切换；第三次快速按下重新算拖动。
fn title_press(position: Point, previous: Option<mouse::Click>) -> (TitlePress, mouse::Click) {
    let click = mouse::Click::new(position, mouse::Button::Left, previous);
    let press = match click.kind() {
        mouse::click::Kind::Double => TitlePress::ToggleMaximize,
        mouse::click::Kind::Single | mouse::click::Kind::Triple => TitlePress::Drag,
    };
    (press, click)
}

impl<Message: Clone> Widget<Message, iced::Theme, iced::Renderer> for TitleDragSurface<Message> {
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<PreviousClick>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(PreviousClick::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, self.height)
    }

    fn layout(
        &mut self,
        _tree: &mut widget::Tree,
        _renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.resolve(Length::Fill, self.height, Size::ZERO))
    }

    fn update(
        &mut self,
        tree: &mut widget::Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &iced::Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let Some(position) = cursor.position_over(layout.bounds()) else {
                    return;
                };
                let previous = tree.state.downcast_mut::<PreviousClick>();
                let (press, click) = title_press(position, previous.mouse);
                previous.mouse = Some(click);
                previous.touch = None;
                shell.publish(match press {
                    TitlePress::Drag => self.drag.clone(),
                    TitlePress::ToggleMaximize => self.double_click.clone(),
                });
                shell.capture_event();
            }
            Event::Touch(touch::Event::FingerPressed { position, .. })
                if layout.bounds().contains(*position) =>
            {
                let previous = tree.state.downcast_mut::<PreviousClick>();
                let (press, next_touch) =
                    touch_title_press(*position, Instant::now(), previous.touch);
                previous.touch = next_touch;
                shell.publish(match press {
                    TitlePress::Drag => self.drag.clone(),
                    TitlePress::ToggleMaximize => self.double_click.clone(),
                });
                shell.capture_event();
            }
            _ => {}
        }
    }

    fn draw(
        &self,
        _tree: &widget::Tree,
        _renderer: &mut iced::Renderer,
        _theme: &iced::Theme,
        _style: &renderer::Style,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_quick_press_toggles_maximize_and_third_starts_over_as_a_drag() {
        let position = Point::new(80.0, 16.0);
        let (first, click) = title_press(position, None);
        assert_eq!(first, TitlePress::Drag);
        let (second, click) = title_press(position, Some(click));
        assert_eq!(second, TitlePress::ToggleMaximize);
        let (third, _) = title_press(position, Some(click));
        assert_eq!(third, TitlePress::Drag);
    }

    #[test]
    fn touch_double_tap_allows_finger_drift_and_third_tap_starts_over() {
        let now = Instant::now();
        let p1 = Point::new(80.0, 16.0);
        let p2 = Point::new(95.0, 18.0);
        let (first, state) = touch_title_press(p1, now, None);
        assert_eq!(first, TitlePress::Drag);
        let (second, state) =
            touch_title_press(p2, now + Duration::from_millis(180), state);
        assert_eq!(second, TitlePress::ToggleMaximize);
        let (third, _) = touch_title_press(p2, now + Duration::from_millis(260), state);
        assert_eq!(third, TitlePress::Drag);
    }
}
