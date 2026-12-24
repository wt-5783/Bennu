//! 带位置的指针区：按下、滚轮、双击时把指针在区里的位置一起交出去。
//!
//! iced 的 `mouse_area` 只有 `on_move` 给位置，要拿到「按下、滚轮时指针在哪」只能每次移动都发消息；
//! 每条消息都要重建、重画所有窗口，指针在图片、文档上随便晃一下，主窗口也跟着画。这里位置随
//! 按下、滚轮、双击一起交出去，移动只在视图挂上 `on_move` 时（正在拖：平移图片、拖选文字）才报告，
//! 而且每帧最多一次（见 `HeldMove`）。语义照 `mouse_area`：移动、按下、滚轮都只在指针在区里时算。

use std::time::{Duration, Instant};

use iced::advanced::mouse::{click, Click};
use iced::advanced::widget::{tree, Operation, Tree};
use iced::advanced::{layout, overlay, renderer, Clipboard, Layout, Shell, Widget};
use iced::{mouse, touch, Element, Event, Length, Point, Rectangle, Size, Vector};

use bennu_theme::pointer_tracker::HeldMove;
use bennu_theme::touch::{TouchRole, TouchZoneMarker};

const TOUCH_DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(350);
const TOUCH_DOUBLE_TAP_DISTANCE: f32 = 28.0;

type OnPoint<'a, Message> = Box<dyn Fn(Point) -> Message + 'a>;

pub struct PointerArea<'a, Message, Theme, Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    on_press: Option<OnPoint<'a, Message>>,
    on_move: Option<OnPoint<'a, Message>>,
    on_release: Option<Message>,
    on_double_click: Option<OnPoint<'a, Message>>,
    on_scroll: Option<Box<dyn Fn(mouse::ScrollDelta, Point) -> Message + 'a>>,
    on_pinch: Option<Box<dyn Fn(f32, Point, Vector) -> Message + 'a>>,
    on_exit: Option<Message>,
    interaction: Option<mouse::Interaction>,
}

pub fn pointer_area<'a, Message, Theme, Renderer>(
    content: impl Into<Element<'a, Message, Theme, Renderer>>,
) -> PointerArea<'a, Message, Theme, Renderer> {
    PointerArea {
        content: content.into(),
        on_press: None,
        on_move: None,
        on_release: None,
        on_double_click: None,
        on_scroll: None,
        on_pinch: None,
        on_exit: None,
        interaction: None,
    }
}

impl<'a, Message, Theme, Renderer> PointerArea<'a, Message, Theme, Renderer> {
    /// 左键按下，给出按在区里的位置（区的左上角为原点）。
    pub fn on_press(mut self, on_press: impl Fn(Point) -> Message + 'a) -> Self {
        self.on_press = Some(Box::new(on_press));
        self
    }

    /// 指针在区里移动（或区被挪动）时的位置：只在正拖着时挂上。
    pub fn on_move(mut self, on_move: impl Fn(Point) -> Message + 'a) -> Self {
        self.on_move = Some(Box::new(on_move));
        self
    }

    pub fn on_release(mut self, message: Message) -> Self {
        self.on_release = Some(message);
        self
    }

    pub fn on_double_click(mut self, on_double_click: impl Fn(Point) -> Message + 'a) -> Self {
        self.on_double_click = Some(Box::new(on_double_click));
        self
    }

    /// 滚轮，连同指针在区里的位置（缩放的锚点）。
    pub fn on_scroll(
        mut self,
        on_scroll: impl Fn(mouse::ScrollDelta, Point) -> Message + 'a,
    ) -> Self {
        self.on_scroll = Some(Box::new(on_scroll));
        self
    }

    /// 双指捏合缩放：传入倍率、本地锚点、以及双指中心的平移增量（也同时启用触屏单指平移与双击）。
    pub fn on_pinch(
        mut self,
        on_pinch: impl Fn(f32, Point, Vector) -> Message + 'a,
    ) -> Self {
        self.on_pinch = Some(Box::new(on_pinch));
        self
    }

    pub fn on_exit(mut self, message: Message) -> Self {
        self.on_exit = Some(message);
        self
    }

    pub fn interaction(mut self, interaction: mouse::Interaction) -> Self {
        self.interaction = Some(interaction);
        self
    }
}

#[derive(Default)]
struct State {
    hovered: bool,
    cursor: Option<Point>,
    bounds: Rectangle,
    previous_click: Option<Click>,
    held_move: HeldMove,
    touches: Vec<(touch::Finger, Point)>,
    last_touch_tap: Option<(Point, Instant)>,
    touch_panning: bool,
    pending_pinch: Option<(f32, Point, Vector)>,
}

impl<'a, Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for PointerArea<'a, Message, Theme, Renderer>
where
    Message: Clone,
    Renderer: iced::advanced::Renderer,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if self.on_pinch.is_some() {
            operation.custom(None, layout.bounds(), &mut TouchZoneMarker(TouchRole::NativeTouch));
        }
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        if let (Some(position), Some(on_move)) = (state.held_move.due_before(event), &self.on_move)
        {
            shell.publish(on_move(position));
        }
        if !matches!(event, Event::Touch(touch::Event::FingerMoved { .. })) {
            if let (Some((multiplier, anchor, pan_delta)), Some(on_pinch)) =
                (state.pending_pinch.take(), &self.on_pinch)
            {
                shell.publish(on_pinch(multiplier, anchor, pan_delta));
            }
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if shell.is_event_captured() {
            return;
        }
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();

        if self.on_pinch.is_some() {
            if let Event::Touch(touch_event) = event {
                let to_local = |pos: Point| Point::new(pos.x - bounds.x, pos.y - bounds.y);
                match *touch_event {
                    touch::Event::FingerPressed { id, position } => {
                        if state.touches.is_empty() && !bounds.contains(position) {
                            return;
                        }
                        if let Some(existing) = state.touches.iter_mut().find(|(f, _)| *f == id) {
                            existing.1 = position;
                        } else {
                            state.touches.push((id, position));
                        }
                        if state.touches.len() == 1 {
                            let now = Instant::now();
                            let local = to_local(position);
                            let is_double_tap = state.last_touch_tap.take().is_some_and(
                                |(prev_pos, prev_at)| {
                                    now.duration_since(prev_at) <= TOUCH_DOUBLE_TAP_WINDOW
                                        && prev_pos.distance(position) <= TOUCH_DOUBLE_TAP_DISTANCE
                                },
                            );
                            if is_double_tap {
                                if let Some(on_double_click) = &self.on_double_click {
                                    shell.publish(on_double_click(local));
                                }
                            } else {
                                state.last_touch_tap = Some((position, now));
                                state.touch_panning = true;
                                if let Some(on_press) = &self.on_press {
                                    shell.publish(on_press(local));
                                }
                            }
                            shell.capture_event();
                        } else if state.touches.len() == 2 {
                            state.last_touch_tap = None;
                            if state.touch_panning {
                                state.touch_panning = false;
                                if let (Some(pos), Some(on_move)) =
                                    (state.held_move.take(), &self.on_move)
                                {
                                    shell.publish(on_move(pos));
                                }
                                if let Some(on_release) = &self.on_release {
                                    shell.publish(on_release.clone());
                                }
                            }
                            shell.capture_event();
                        }
                        return;
                    }
                    touch::Event::FingerMoved { id, position } => {
                        let Some(idx) = state.touches.iter().position(|(f, _)| *f == id) else {
                            return;
                        };
                        if state.touches.len() >= 2 {
                            let p0 = state.touches[0].1;
                            let p1 = state.touches[1].1;
                            let prev_dist = p0.distance(p1).max(1.0);
                            let prev_mid = Point::new((p0.x + p1.x) * 0.5, (p0.y + p1.y) * 0.5);

                            state.touches[idx].1 = position;
                            let n0 = state.touches[0].1;
                            let n1 = state.touches[1].1;
                            let curr_dist = n0.distance(n1).max(1.0);
                            let curr_mid = Point::new((n0.x + n1.x) * 0.5, (n0.y + n1.y) * 0.5);

                            let mult = (curr_dist / prev_dist).clamp(0.5, 2.0);
                            let pan_delta = curr_mid - prev_mid;
                            let anchor = to_local(curr_mid);
                            match &mut state.pending_pinch {
                                Some((acc_mult, acc_anchor, acc_pan)) => {
                                    *acc_mult *= mult;
                                    *acc_anchor = anchor;
                                    *acc_pan = *acc_pan + pan_delta;
                                }
                                None => {
                                    state.pending_pinch = Some((mult, anchor, pan_delta));
                                }
                            }
                            shell.request_redraw();
                            shell.capture_event();
                        } else {
                            state.touches[idx].1 = position;
                            if let Some((tap_pos, _)) = state.last_touch_tap {
                                if tap_pos.distance(position) > 10.0 {
                                    state.last_touch_tap = None;
                                }
                            }
                            if state.touch_panning {
                                state.held_move.hold(to_local(position), shell);
                            }
                            shell.capture_event();
                        }
                        return;
                    }
                    touch::Event::FingerLifted { id, .. } | touch::Event::FingerLost { id, .. } => {
                        let Some(idx) = state.touches.iter().position(|(f, _)| *f == id) else {
                            return;
                        };
                        if let (Some((multiplier, anchor, pan_delta)), Some(on_pinch)) =
                            (state.pending_pinch.take(), &self.on_pinch)
                        {
                            shell.publish(on_pinch(multiplier, anchor, pan_delta));
                        }
                        if let (Some(pos), Some(on_move)) = (state.held_move.take(), &self.on_move)
                        {
                            shell.publish(on_move(pos));
                        }
                        state.touches.remove(idx);
                        if state.touches.is_empty() {
                            if state.touch_panning {
                                state.touch_panning = false;
                                if let Some(on_release) = &self.on_release {
                                    shell.publish(on_release.clone());
                                }
                            }
                        } else if state.touches.len() == 1 {
                            let remaining_local = to_local(state.touches[0].1);
                            state.touch_panning = true;
                            if let Some(on_press) = &self.on_press {
                                shell.publish(on_press(remaining_local));
                            }
                        }
                        shell.capture_event();
                        return;
                    }
                }
            }
        }
        let inside = cursor.position_in(bounds);
        if state.cursor != cursor.position() || state.bounds != bounds {
            let was_hovered = state.hovered;
            state.hovered = inside.is_some();
            state.cursor = cursor.position();
            state.bounds = bounds;
            match (&self.on_move, inside) {
                (Some(_), Some(position)) => state.held_move.hold(position, shell),
                (on_move, _) => {
                    // 指针出了这个区：攒着的位置赶在接手的那个区（拖选跨页）之前发出去。
                    if let (Some(on_move), Some(position)) = (on_move, state.held_move.take()) {
                        shell.publish(on_move(position));
                    }
                    if was_hovered && !state.hovered {
                        if let Some(on_exit) = &self.on_exit {
                            shell.publish(on_exit.clone());
                        }
                    }
                }
            }
        }
        let Some(position) = inside else {
            return;
        };
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if let Some(on_press) = &self.on_press {
                    shell.publish(on_press(position));
                    shell.capture_event();
                }
                if let Some(on_double_click) = &self.on_double_click {
                    let click = Click::new(
                        cursor.position().unwrap_or(position),
                        mouse::Button::Left,
                        state.previous_click,
                    );
                    if click.kind() == click::Kind::Double {
                        shell.publish(on_double_click(position));
                    }
                    state.previous_click = Some(click);
                    shell.capture_event();
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                if let Some(on_release) = &self.on_release {
                    shell.publish(on_release.clone());
                }
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                if let Some(on_scroll) = &self.on_scroll {
                    shell.publish(on_scroll(*delta, position));
                    shell.capture_event();
                }
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let content = self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        );
        match (self.interaction, content) {
            (Some(interaction), mouse::Interaction::None) if cursor.is_over(layout.bounds()) => {
                interaction
            }
            _ => content,
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message, Theme, Renderer> From<PointerArea<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: Clone + 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    fn from(area: PointerArea<'a, Message, Theme, Renderer>) -> Self {
        Element::new(area)
    }
}

#[cfg(test)]
#[path = "pointer_area_tests.rs"]
mod tests;
