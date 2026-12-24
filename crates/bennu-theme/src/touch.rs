//! 窗口根部触屏手势与滚动仲裁：
//!
//! - 轻点（移动不超过 [`TOUCH_SLOP`] 且短按）：抬起时回放完整的左键按下+松开，控件状态与鼠标点击一致；
//! - 滑动（超过 [`TOUCH_SLOP`]）：优先命中可滚动区域，接管并驱动惯性/边缘回弹（复用 [`TouchScroll`]）；
//!   若不在任何滚动区里，则回放左键按住拖动（窗口拖动面、边缘缩放、框选等）；
//! - 长按（停留 [`LONG_PRESS_DURATION`]）：显示反馈圆环并触发右键菜单；
//! - 双指：捏合缩放（合成 Ctrl+滚轮）或双指横滑前进/后退；
//! - 标记区（[`direct_touch`] / [`native_touch`] / 滚动条轨道）：跳过等待，直接进入左键拖动或原生多指手势。

use std::any::Any;
use std::time::{Duration, Instant};

use iced::advanced::renderer::Quad;
use iced::advanced::widget::operation::scrollable::{AbsoluteOffset, Scrollable};
use iced::advanced::widget::{self, tree, Operation, Tree};
use iced::advanced::{layout, overlay, renderer, Clipboard, Layout, Shell, Widget};
use iced::{
    keyboard, mouse, touch, window, Border, Color, Element, Event, Length, Point, Rectangle, Size,
    Vector,
};

use crate::pointer_tracker::PointerPosition;
use crate::scrollbar::ScrollbarTrackHit;
use crate::smooth_scroll::{
    Orientation, ScrollTarget, SmoothScrollAxis, TouchScroll, TouchScrollCommand, TouchScrollSlot,
};
use crate::ui_colors;

const TOUCH_SLOP: f32 = 10.0;
const LONG_PRESS_DURATION: Duration = Duration::from_millis(450);
const LONG_PRESS_HINT_DELAY: Duration = Duration::from_millis(160);
const PINCH_ZOOM_SLOP: f32 = 16.0;
const PINCH_STEP_RATIO: f32 = 1.18;
const TWO_FINGER_SWIPE_DISTANCE: f32 = 72.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchRole {
    /// 滑杆、滚动条轨道、分割线、菜单屏障等：按下立即转为左键按住拖动，不等待滑屏判定。
    DirectDrag,
    /// 图片缩放等原生多指区域：把原始 `Event::Touch` 直接交给子控件。
    NativeTouch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchZoneMarker(pub TouchRole);

/// 双指横滑导航消息（后退 / 前进）。
#[derive(Debug, Clone)]
pub struct TouchNavigation<Message> {
    pub back: Message,
    pub forward: Message,
}

/// 长按提示圆环的颜色来源：业务窗口用 `iced::Theme`，单测用 `()`。
pub trait TouchRingTheme {
    fn touch_ring_color(&self) -> Color;
}

impl TouchRingTheme for iced::Theme {
    fn touch_ring_color(&self) -> Color {
        ui_colors(self).primary
    }
}

impl TouchRingTheme for () {
    fn touch_ring_color(&self) -> Color {
        Color::WHITE
    }
}

/// 标记一块区域在触屏下立即按左键拖动处理（滑杆、分割线、颜色条等）。
pub fn direct_touch<'a, Message, Theme, Renderer>(
    content: impl Into<Element<'a, Message, Theme, Renderer>>,
) -> Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    Element::new(TouchZone {
        content: content.into(),
        role: TouchRole::DirectDrag,
    })
}

/// 标记一块区域自己处理原生多指触屏事件（如图片双指捏合缩放）。
pub fn native_touch<'a, Message, Theme, Renderer>(
    content: impl Into<Element<'a, Message, Theme, Renderer>>,
) -> Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    Element::new(TouchZone {
        content: content.into(),
        role: TouchRole::NativeTouch,
    })
}

/// 包住整个窗口内容，提供统一的触屏手势识别、惯性滚动、长按右键与双指导航/缩放。
pub fn touch_surface<'a, Message, Theme, Renderer>(
    content: impl Into<Element<'a, Message, Theme, Renderer>>,
    pointer_position: Option<PointerPosition>,
    navigation: Option<TouchNavigation<Message>>,
) -> Element<'a, Message, Theme, Renderer>
where
    Message: Clone + 'a,
    Theme: TouchRingTheme + 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    Element::new(TouchSurface {
        content: content.into(),
        pointer_position,
        navigation,
    })
}

struct TouchZone<'a, Message, Theme, Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    role: TouchRole,
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for TouchZone<'_, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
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
        operation.custom(None, layout.bounds(), &mut TouchZoneMarker(self.role));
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
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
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

struct TouchSurface<'a, Message, Theme, Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    pointer_position: Option<PointerPosition>,
    navigation: Option<TouchNavigation<Message>>,
}

#[derive(Debug)]
struct TouchSurfaceState {
    main: TouchEngine,
    overlay: TouchEngine,
}

impl Default for TouchSurfaceState {
    fn default() -> Self {
        Self {
            main: TouchEngine::new(false, true),
            overlay: TouchEngine::new(true, false),
        }
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for TouchSurface<'_, Message, Theme, Renderer>
where
    Message: Clone,
    Theme: TouchRingTheme,
    Renderer: iced::advanced::Renderer,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<TouchSurfaceState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(TouchSurfaceState::default())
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
        let engine = &mut tree.state.downcast_mut::<TouchSurfaceState>().main;
        let child = self.content.as_widget_mut();
        let child_tree = &mut tree.children[0];
        let mut target = WidgetTarget {
            widget: child,
            tree: child_tree,
            layout,
            renderer,
            clipboard,
            viewport,
        };
        engine.handle_event(
            event,
            cursor,
            layout.bounds(),
            self.pointer_position.as_ref(),
            self.navigation.as_ref(),
            shell,
            &mut target,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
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
        let state = tree.state.downcast_ref::<TouchSurfaceState>();
        state.main.draw_long_press_ring(renderer, theme, viewport);
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let Tree {
            state, children, ..
        } = tree;
        let overlay_engine = &mut state.downcast_mut::<TouchSurfaceState>().overlay;
        let Some(inner) = self.content.as_widget_mut().overlay(
            &mut children[0],
            layout,
            renderer,
            viewport,
            translation,
        ) else {
            overlay_engine.reset();
            return None;
        };
        Some(overlay::Element::new(Box::new(TouchSurfaceOverlay {
            inner,
            engine: overlay_engine,
            pointer_position: self.pointer_position.clone(),
            window_bounds: *viewport,
        })))
    }
}

struct TouchSurfaceOverlay<'b, Message, Theme, Renderer> {
    inner: overlay::Element<'b, Message, Theme, Renderer>,
    engine: &'b mut TouchEngine,
    pointer_position: Option<PointerPosition>,
    window_bounds: Rectangle,
}

impl<'b, Message, Theme, Renderer> overlay::Overlay<Message, Theme, Renderer>
    for TouchSurfaceOverlay<'b, Message, Theme, Renderer>
where
    Message: Clone + 'b,
    Theme: 'b,
    Renderer: iced::advanced::Renderer + 'b,
{
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        self.window_bounds = Rectangle::new(Point::ORIGIN, bounds);
        self.inner.as_overlay_mut().layout(renderer, bounds)
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        self.inner
            .as_overlay()
            .draw(renderer, theme, style, layout, cursor);
    }

    fn operate(
        &mut self,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.inner
            .as_overlay_mut()
            .operate(layout, renderer, operation);
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        let mut target = OverlayTarget {
            overlay: &mut self.inner,
            layout,
            renderer,
            clipboard,
        };
        let bounds = if self.window_bounds.width > 0.0 && self.window_bounds.height > 0.0 {
            self.window_bounds
        } else {
            layout.bounds()
        };
        self.engine.handle_event(
            event,
            cursor,
            bounds,
            self.pointer_position.as_ref(),
            None,
            shell,
            &mut target,
        );
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.inner
            .as_overlay()
            .mouse_interaction(layout, cursor, renderer)
    }

    fn overlay<'c>(
        &'c mut self,
        layout: Layout<'c>,
        renderer: &Renderer,
    ) -> Option<overlay::Element<'c, Message, Theme, Renderer>> {
        self.inner.as_overlay_mut().overlay(layout, renderer)
    }

    fn index(&self) -> f32 {
        self.inner.as_overlay().index()
    }
}

trait EventTarget<Message> {
    fn operate(&mut self, operation: &mut dyn Operation);
    fn update(
        &mut self,
        event: &Event,
        cursor: mouse::Cursor,
        shell: &mut Shell<'_, Message>,
    );
}

struct WidgetTarget<'a, 'b, Message, Theme, Renderer> {
    widget: &'b mut dyn Widget<Message, Theme, Renderer>,
    tree: &'b mut Tree,
    layout: Layout<'b>,
    renderer: &'b Renderer,
    clipboard: &'b mut dyn Clipboard,
    viewport: &'a Rectangle,
}

impl<Message, Theme, Renderer> EventTarget<Message>
    for WidgetTarget<'_, '_, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
    fn operate(&mut self, operation: &mut dyn Operation) {
        self.widget
            .operate(self.tree, self.layout, self.renderer, operation);
    }

    fn update(
        &mut self,
        event: &Event,
        cursor: mouse::Cursor,
        shell: &mut Shell<'_, Message>,
    ) {
        self.widget.update(
            self.tree,
            event,
            self.layout,
            cursor,
            self.renderer,
            self.clipboard,
            shell,
            self.viewport,
        );
    }
}

struct OverlayTarget<'a, 'b, Message, Theme, Renderer> {
    overlay: &'a mut overlay::Element<'b, Message, Theme, Renderer>,
    layout: Layout<'a>,
    renderer: &'a Renderer,
    clipboard: &'a mut dyn Clipboard,
}

impl<Message, Theme, Renderer> EventTarget<Message>
    for OverlayTarget<'_, '_, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
    fn operate(&mut self, operation: &mut dyn Operation) {
        self.overlay
            .as_overlay_mut()
            .operate(self.layout, self.renderer, operation);
    }

    fn update(
        &mut self,
        event: &Event,
        cursor: mouse::Cursor,
        shell: &mut Shell<'_, Message>,
    ) {
        self.overlay.as_overlay_mut().update(
            event,
            self.layout,
            cursor,
            self.renderer,
            self.clipboard,
            shell,
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollTargetKind {
    Slot(usize),
    Plain(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ScrollCandidate {
    target: ScrollTargetKind,
    axis: SmoothScrollAxis,
    can_x: bool,
    can_y: bool,
    is_animating: bool,
}

struct TouchHitProbe {
    position: Point,
    translation: Vector,
    visible_clip: Rectangle,
    pending_scrollable_coords: Option<(Vector, Rectangle)>,
    slot_ordinal: usize,
    scrollable_ordinal: usize,
    pending_slot: Option<(usize, SmoothScrollAxis, bool, Rectangle)>,
    direct_role: Option<TouchRole>,
    candidates: Vec<ScrollCandidate>,
}

impl TouchHitProbe {
    fn new(position: Point, root_bounds: Rectangle) -> Self {
        Self {
            position,
            translation: Vector::ZERO,
            visible_clip: root_bounds,
            pending_scrollable_coords: None,
            slot_ordinal: 0,
            scrollable_ordinal: 0,
            pending_slot: None,
            direct_role: None,
            candidates: Vec::new(),
        }
    }

    fn surface_bounds(&self, bounds: Rectangle) -> Option<Rectangle> {
        let shifted = Rectangle::new(bounds.position() - self.translation, bounds.size());
        shifted.intersection(&self.visible_clip)
    }

    fn contains(&self, bounds: Rectangle) -> bool {
        self.surface_bounds(bounds)
            .is_some_and(|visible| visible.contains(self.position))
    }
}

impl Operation for TouchHitProbe {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let prev_translation = self.translation;
        let prev_clip = self.visible_clip;
        if let Some((translation, clip)) = self.pending_scrollable_coords.take() {
            self.translation = translation;
            self.visible_clip = clip;
        }
        operate(self);
        self.translation = prev_translation;
        self.visible_clip = prev_clip;
    }

    fn custom(&mut self, _id: Option<&widget::Id>, bounds: Rectangle, state: &mut dyn Any) {
        if let Some(marker) = state.downcast_ref::<TouchZoneMarker>() {
            if self.contains(bounds) {
                self.direct_role = Some(marker.0);
            }
            return;
        }
        if let Some(tracks) = state.downcast_ref::<ScrollbarTrackHit>() {
            if tracks.vertical.is_some_and(|rect| self.contains(rect))
                || tracks.horizontal.is_some_and(|rect| self.contains(rect))
            {
                self.direct_role = Some(TouchRole::DirectDrag);
            }
            return;
        }
        if let Some(slot) = state.downcast_ref::<TouchScrollSlot>() {
            let ordinal = self.slot_ordinal;
            self.slot_ordinal += 1;
            if slot.standalone {
                if self.contains(bounds) {
                    self.candidates.push(ScrollCandidate {
                        target: ScrollTargetKind::Slot(ordinal),
                        axis: slot.axis,
                        can_x: slot.can_scroll_x,
                        can_y: slot.can_scroll_y,
                        is_animating: slot.is_animating,
                    });
                }
            } else {
                self.pending_slot = self
                    .surface_bounds(bounds)
                    .map(|slot_bounds| (ordinal, slot.axis, slot.is_animating, slot_bounds));
            }
        }
    }

    fn scrollable(
        &mut self,
        _id: Option<&widget::Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        let ordinal = self.scrollable_ordinal;
        self.scrollable_ordinal += 1;
        let paired_slot = self.pending_slot.take();
        let max_x = (content_bounds.width - bounds.width).max(0.0);
        let max_y = (content_bounds.height - bounds.height).max(0.0);
        let visible = self.surface_bounds(bounds);
        if let Some(visible_rect) = visible.filter(|rect| rect.contains(self.position)) {
            let (target, axis, is_animating) = match paired_slot {
                Some((slot_ord, axis, is_animating, slot_bounds))
                    if slot_contains_scrollable(slot_bounds, visible_rect) =>
                {
                    (ScrollTargetKind::Slot(slot_ord), axis, is_animating)
                }
                _ => (ScrollTargetKind::Plain(ordinal), SmoothScrollAxis::Both, false),
            };
            self.candidates.push(ScrollCandidate {
                target,
                axis,
                can_x: max_x > 0.5,
                can_y: max_y > 0.5,
                is_animating,
            });
        }
        let next_clip = visible.unwrap_or_else(|| Rectangle::new(Point::ORIGIN, Size::ZERO));
        self.pending_scrollable_coords = Some((self.translation + translation, next_clip));
    }
}

struct SlotDispatchOp {
    target_ordinal: usize,
    current_ordinal: usize,
    command: Option<TouchScrollCommand>,
}

impl SlotDispatchOp {
    fn new(target_ordinal: usize, command: TouchScrollCommand) -> Self {
        Self {
            target_ordinal,
            current_ordinal: 0,
            command: Some(command),
        }
    }
}

impl Operation for SlotDispatchOp {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if self.command.is_some() {
            operate(self);
        }
    }

    fn custom(&mut self, _id: Option<&widget::Id>, _bounds: Rectangle, state: &mut dyn Any) {
        let Some(slot) = state.downcast_mut::<TouchScrollSlot>() else {
            return;
        };
        let ordinal = self.current_ordinal;
        self.current_ordinal += 1;
        if ordinal == self.target_ordinal {
            slot.pending = self.command.take();
        }
    }
}

struct PlainScrollTarget<'a> {
    state: &'a mut dyn Scrollable,
    bounds: Rectangle,
    content_bounds: Rectangle,
    offset: Vector,
}

impl PlainScrollTarget<'_> {
    fn max(&self) -> Vector {
        Vector::new(
            (self.content_bounds.width - self.bounds.width).max(0.0),
            (self.content_bounds.height - self.bounds.height).max(0.0),
        )
    }

    fn scroll_by(&mut self, delta: Vector) {
        let max = self.max();
        self.offset = Vector::new(
            (self.offset.x + delta.x).clamp(0.0, max.x),
            (self.offset.y + delta.y).clamp(0.0, max.y),
        );
        self.state.scroll_by(
            AbsoluteOffset {
                x: delta.x,
                y: delta.y,
            },
            self.bounds,
            self.content_bounds,
        );
    }
}

impl ScrollTarget for PlainScrollTarget<'_> {
    fn scroll(&mut self, orientation: Orientation, delta: f32) -> (f32, f32) {
        let max = self.max();
        let (offset, max_axis, unit) = match orientation {
            Orientation::Horizontal => (self.offset.x, max.x, Vector::new(1.0, 0.0)),
            Orientation::Vertical => (self.offset.y, max.y, Vector::new(0.0, 1.0)),
        };
        if max_axis <= 0.0 {
            return (0.0, 0.0);
        }
        let target = offset + delta;
        let reached = target.clamp(0.0, max_axis);
        let scrolled = reached - offset;
        if scrolled != 0.0 {
            self.scroll_by(unit * scrolled);
        }
        (scrolled, target - reached)
    }

    fn extent(&self, orientation: Orientation) -> f32 {
        match orientation {
            Orientation::Horizontal => self.bounds.width,
            Orientation::Vertical => self.bounds.height,
        }
    }
}

enum PlainAction<'a> {
    Follow {
        touch: &'a mut TouchScroll,
        delta: Vector,
        at: Instant,
    },
    Advance {
        touch: &'a mut TouchScroll,
        at: Instant,
    },
}

struct PlainScrollOp<'a> {
    target_ordinal: usize,
    current_ordinal: usize,
    action: Option<PlainAction<'a>>,
}

impl Operation for PlainScrollOp<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if self.action.is_some() {
            operate(self);
        }
    }

    fn scrollable(
        &mut self,
        _id: Option<&widget::Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn Scrollable,
    ) {
        let ordinal = self.current_ordinal;
        self.current_ordinal += 1;
        if ordinal != self.target_ordinal {
            return;
        }
        let Some(action) = self.action.take() else {
            return;
        };
        let mut target = PlainScrollTarget {
            state,
            bounds,
            content_bounds,
            offset: translation,
        };
        match action {
            PlainAction::Follow { touch, delta, at } => touch.follow_touch(delta, at, &mut target),
            PlainAction::Advance { touch, at } => touch.advance(at, &mut target),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ActiveFinger {
    id: touch::Finger,
    current: Point,
    previous: Point,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MultiTouchKind {
    Undecided,
    Pinch,
    Swiped,
}

#[derive(Debug)]
enum GestureMode {
    Idle,
    Pending {
        finger: touch::Finger,
        start: Point,
        started_at: Instant,
        stopped_momentum: bool,
        grabbed_target: Option<ScrollTargetKind>,
        candidates: Vec<ScrollCandidate>,
    },
    Scrolling {
        finger: touch::Finger,
        candidate: ScrollCandidate,
        last: Point,
    },
    DirectDrag {
        finger: touch::Finger,
    },
    NativeTouch,
    LongPressed,
    Consumed,
    MultiTouch {
        initial_distance: f32,
        last_distance: f32,
        initial_midpoint: Point,
        accumulated_zoom: f32,
        kind: MultiTouchKind,
    },
}

#[derive(Debug)]
struct TouchEngine {
    is_overlay: bool,
    allow_long_press: bool,
    active_fingers: Vec<ActiveFinger>,
    mode: GestureMode,
    real_modifiers: keyboard::Modifiers,
    plain_target: Option<usize>,
    plain_touch: TouchScroll,
}

impl TouchEngine {
    fn new(is_overlay: bool, allow_long_press: bool) -> Self {
        Self {
            is_overlay,
            allow_long_press,
            active_fingers: Vec::new(),
            mode: GestureMode::Idle,
            real_modifiers: keyboard::Modifiers::default(),
            plain_target: None,
            plain_touch: TouchScroll::default(),
        }
    }

    fn reset(&mut self) {
        self.active_fingers.clear();
        self.mode = GestureMode::Idle;
        self.plain_target = None;
        self.plain_touch.stop();
    }

    fn draw_long_press_ring<Theme, Renderer>(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        viewport: &Rectangle,
    ) where
        Theme: TouchRingTheme,
        Renderer: iced::advanced::Renderer,
    {
        let GestureMode::Pending {
            start,
            started_at,
            stopped_momentum: false,
            ..
        } = self.mode
        else {
            return;
        };
        let elapsed = Instant::now().saturating_duration_since(started_at);
        if elapsed < LONG_PRESS_HINT_DELAY {
            return;
        }
        let span = LONG_PRESS_DURATION
            .saturating_sub(LONG_PRESS_HINT_DELAY)
            .as_secs_f32()
            .max(0.001);
        let t = ((elapsed - LONG_PRESS_HINT_DELAY).as_secs_f32() / span).clamp(0.0, 1.0);
        let radius = 12.0 + 14.0 * t;
        let alpha = 0.15 + 0.45 * t;
        let primary = theme.touch_ring_color();
        let bounds = Rectangle::new(
            Point::new(start.x - radius, start.y - radius),
            Size::new(radius * 2.0, radius * 2.0),
        );
        renderer.with_layer(*viewport, |renderer| {
            renderer.fill_quad(
                Quad {
                    bounds,
                    border: Border {
                        color: Color { a: alpha, ..primary },
                        width: 2.0,
                        radius: radius.into(),
                    },
                    ..Quad::default()
                },
                Color::TRANSPARENT,
            );
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_event<Message: Clone>(
        &mut self,
        event: &Event,
        cursor: mouse::Cursor,
        bounds: Rectangle,
        pointer_position: Option<&PointerPosition>,
        navigation: Option<&TouchNavigation<Message>>,
        shell: &mut Shell<'_, Message>,
        target: &mut impl EventTarget<Message>,
    ) {
        if let Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) = event {
            self.real_modifiers = *modifiers;
        }

        // 抑制 X11 在触屏期间合成的 CursorMoved，防止幽灵悬停或误触发鼠标拖动。
        if matches!(event, Event::Mouse(mouse::Event::CursorMoved { .. }))
            && matches!(
                self.mode,
                GestureMode::Pending { .. }
                    | GestureMode::Scrolling { .. }
                    | GestureMode::LongPressed
                    | GestureMode::Consumed
                    | GestureMode::MultiTouch { .. }
            )
        {
            shell.capture_event();
            return;
        }

        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            self.advance_plain_touch(*now, shell, target);
            self.advance_long_press(*now, pointer_position, shell, target);
            target.update(event, cursor, shell);
            return;
        }

        let Event::Touch(touch_event) = event else {
            target.update(event, cursor, shell);
            return;
        };

        let now = Instant::now();
        match *touch_event {
            touch::Event::FingerPressed { id, position } => {
                self.on_finger_pressed(
                    id,
                    position,
                    now,
                    bounds,
                    pointer_position,
                    shell,
                    target,
                );
            }
            touch::Event::FingerMoved { id, position } => {
                self.on_finger_moved(
                    id,
                    position,
                    now,
                    pointer_position,
                    navigation,
                    shell,
                    target,
                );
            }
            touch::Event::FingerLifted { id, position } => {
                self.on_finger_ended(id, position, false, now, pointer_position, shell, target);
            }
            touch::Event::FingerLost { id, position } => {
                self.on_finger_ended(id, position, true, now, pointer_position, shell, target);
            }
        }
    }

    fn advance_plain_touch<Message>(
        &mut self,
        now: Instant,
        shell: &mut Shell<'_, Message>,
        target: &mut impl EventTarget<Message>,
    ) {
        if self.plain_touch.next_redraw().is_none() {
            return;
        }
        let Some(ordinal) = self.plain_target else {
            self.plain_touch.stop();
            return;
        };
        let mut op = PlainScrollOp {
            target_ordinal: ordinal,
            current_ordinal: 0,
            action: Some(PlainAction::Advance {
                touch: &mut self.plain_touch,
                at: now,
            }),
        };
        target.operate(&mut op);
        if let Some(next) = self.plain_touch.next_redraw() {
            shell.request_redraw_at(next);
        } else if !self.plain_touch.is_held() {
            self.plain_target = None;
        }
    }

    fn advance_long_press<Message>(
        &mut self,
        now: Instant,
        pointer_position: Option<&PointerPosition>,
        shell: &mut Shell<'_, Message>,
        target: &mut impl EventTarget<Message>,
    ) {
        let GestureMode::Pending {
            start,
            started_at,
            stopped_momentum: false,
            ..
        } = self.mode
        else {
            return;
        };
        if !self.allow_long_press {
            return;
        }
        let hint_at = started_at + LONG_PRESS_HINT_DELAY;
        let trigger_at = started_at + LONG_PRESS_DURATION;
        if now >= trigger_at {
            self.mode = GestureMode::LongPressed;
            record_pointer(pointer_position, start, now);
            let avail = mouse::Cursor::Available(start);
            target.update(&Event::Mouse(mouse::Event::CursorMoved { position: start }), avail, shell);
            target.update(
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
                avail,
                shell,
            );
            target.update(
                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                avail,
                shell,
            );
            shell.request_redraw();
        } else if now >= hint_at {
            shell.request_redraw();
        } else {
            shell.request_redraw_at(hint_at);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_finger_pressed<Message>(
        &mut self,
        id: touch::Finger,
        position: Point,
        now: Instant,
        bounds: Rectangle,
        pointer_position: Option<&PointerPosition>,
        shell: &mut Shell<'_, Message>,
        target: &mut impl EventTarget<Message>,
    ) {
        if let Some(existing) = self.active_fingers.iter_mut().find(|finger| finger.id == id) {
            existing.previous = existing.current;
            existing.current = position;
        } else {
            self.active_fingers.push(ActiveFinger {
                id,
                current: position,
                previous: position,
            });
        }
        if self.active_fingers.first().is_some_and(|finger| finger.id == id) {
            record_pointer(pointer_position, position, now);
        }

        if matches!(self.mode, GestureMode::NativeTouch) {
            target.update(
                &Event::Touch(touch::Event::FingerPressed { id, position }),
                mouse::Cursor::Available(position),
                shell,
            );
            return;
        }

        if self.active_fingers.len() == 2 {
            // 收到第二根手指：先干净收尾单指可能已经启动的状态，再进入双指仲裁。
            let old_mode = std::mem::replace(&mut self.mode, GestureMode::Idle);
            match old_mode {
                GestureMode::Scrolling { candidate, .. } => {
                    self.dispatch_scroll_command(
                        candidate.target,
                        TouchScrollCommand::Release { at: now },
                        shell,
                        target,
                    );
                }
                GestureMode::DirectDrag { .. } => {
                    let avail = mouse::Cursor::Available(position);
                    target.update(
                        &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                        avail,
                        shell,
                    );
                }
                GestureMode::Pending {
                    grabbed_target: Some(grabbed),
                    ..
                } => {
                    self.dispatch_scroll_command(
                        grabbed,
                        TouchScrollCommand::Release { at: now },
                        shell,
                        target,
                    );
                }
                _ => {}
            }
            let p0 = self.active_fingers[0].current;
            let p1 = self.active_fingers[1].current;
            let dist = p0.distance(p1).max(1.0);
            let mid = Point::new((p0.x + p1.x) * 0.5, (p0.y + p1.y) * 0.5);
            self.mode = GestureMode::MultiTouch {
                initial_distance: dist,
                last_distance: dist,
                initial_midpoint: mid,
                accumulated_zoom: 1.0,
                kind: MultiTouchKind::Undecided,
            };
            shell.capture_event();
            return;
        }

        if self.active_fingers.len() > 2 {
            shell.capture_event();
            return;
        }

        let mut probe = TouchHitProbe::new(position, bounds);
        target.operate(&mut probe);
        probe.candidates.reverse();

        match probe.direct_role {
            Some(TouchRole::NativeTouch) => {
                self.mode = GestureMode::NativeTouch;
                target.update(
                    &Event::Touch(touch::Event::FingerPressed { id, position }),
                    mouse::Cursor::Available(position),
                    shell,
                );
                return;
            }
            Some(TouchRole::DirectDrag) => {
                self.mode = GestureMode::DirectDrag { finger: id };
                let avail = mouse::Cursor::Available(position);
                target.update(
                    &Event::Mouse(mouse::Event::CursorMoved { position }),
                    avail,
                    shell,
                );
                target.update(
                    &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    avail,
                    shell,
                );
                return;
            }
            None => {}
        }

        // 浮层（右键菜单、下拉菜单、弹窗）里如果没有可滚内容，直接转发左键按下：
        // 若被浮层截获则进入 DirectDrag；若未截获（点在浮层外或穿透层上），清掉这次手指状态，
        // 让主界面层继续接收同一帧的 FingerPressed 完成关闭或点击。
        if self.is_overlay
            && !probe
                .candidates
                .iter()
                .any(|candidate| candidate.can_x || candidate.can_y || candidate.is_animating)
        {
            let avail = mouse::Cursor::Available(position);
            let mut move_msgs = Vec::new();
            let mut move_shell = Shell::new(&mut move_msgs);
            target.update(
                &Event::Mouse(mouse::Event::CursorMoved { position }),
                avail,
                &mut move_shell,
            );
            forward_shell_metadata(shell, &move_shell);
            drop(move_shell);
            for msg in move_msgs {
                shell.publish(msg);
            }

            let mut press_msgs = Vec::new();
            let mut press_shell = Shell::new(&mut press_msgs);
            target.update(
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                avail,
                &mut press_shell,
            );
            let press_captured = press_shell.is_event_captured();
            forward_shell_metadata(shell, &press_shell);
            drop(press_shell);
            for msg in press_msgs {
                shell.publish(msg);
            }

            if press_captured {
                self.mode = GestureMode::DirectDrag { finger: id };
                shell.capture_event();
            } else {
                self.active_fingers.retain(|finger| finger.id != id);
            }
            return;
        }

        let animating_target = probe
            .candidates
            .iter()
            .find(|candidate| {
                candidate.is_animating
                    || matches!(candidate.target, ScrollTargetKind::Plain(ord)
                        if self.plain_target == Some(ord)
                            && (self.plain_touch.is_coasting() || self.plain_touch.next_redraw().is_some()))
            })
            .map(|candidate| candidate.target);

        let stopped_momentum = animating_target.is_some();
        if let Some(grab_target) = animating_target {
            self.dispatch_scroll_command(grab_target, TouchScrollCommand::Grab, shell, target);
        }

        self.mode = GestureMode::Pending {
            finger: id,
            start: position,
            started_at: now,
            stopped_momentum,
            grabbed_target: animating_target,
            candidates: probe.candidates,
        };
        if !stopped_momentum && self.allow_long_press {
            shell.request_redraw_at(now + LONG_PRESS_HINT_DELAY);
        }
        shell.capture_event();
    }

    #[allow(clippy::too_many_arguments)]
    fn on_finger_moved<Message: Clone>(
        &mut self,
        id: touch::Finger,
        position: Point,
        now: Instant,
        pointer_position: Option<&PointerPosition>,
        navigation: Option<&TouchNavigation<Message>>,
        shell: &mut Shell<'_, Message>,
        target: &mut impl EventTarget<Message>,
    ) {
        let mut prev_pos = position;
        if let Some(finger) = self.active_fingers.iter_mut().find(|finger| finger.id == id) {
            finger.previous = finger.current;
            prev_pos = finger.previous;
            finger.current = position;
        }
        if self.active_fingers.first().is_some_and(|finger| finger.id == id) {
            record_pointer(pointer_position, position, now);
        }

        match &mut self.mode {
            GestureMode::NativeTouch => {
                target.update(
                    &Event::Touch(touch::Event::FingerMoved { id, position }),
                    mouse::Cursor::Available(position),
                    shell,
                );
            }
            GestureMode::DirectDrag { finger } if *finger == id => {
                target.update(
                    &Event::Mouse(mouse::Event::CursorMoved { position }),
                    mouse::Cursor::Available(position),
                    shell,
                );
                shell.capture_event();
            }
            GestureMode::LongPressed | GestureMode::Consumed => {
                shell.capture_event();
            }
            GestureMode::Pending {
                finger,
                start,
                candidates,
                ..
            } if *finger == id => {
                let start = *start;
                if start.distance(position) <= TOUCH_SLOP {
                    shell.capture_event();
                    return;
                }
                let drag = position - start;
                if let Some(candidate) = choose_scroll_target(candidates, drag) {
                    let delta = project_delta(candidate, -(position - prev_pos));
                    self.mode = GestureMode::Scrolling {
                        finger: id,
                        candidate,
                        last: position,
                    };
                    self.dispatch_scroll_command(
                        candidate.target,
                        TouchScrollCommand::Follow { delta, at: now },
                        shell,
                        target,
                    );
                    shell.capture_event();
                    shell.request_redraw();
                } else if candidates.is_empty() {
                    // 落在任何滚动区外（顶栏拖动面、边缘缩放区、输入框选字）：转为左键拖放。
                    self.mode = GestureMode::DirectDrag { finger: id };
                    let start_cursor = mouse::Cursor::Available(start);
                    target.update(
                        &Event::Mouse(mouse::Event::CursorMoved { position: start }),
                        start_cursor,
                        shell,
                    );
                    target.update(
                        &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                        start_cursor,
                        shell,
                    );
                    target.update(
                        &Event::Mouse(mouse::Event::CursorMoved { position }),
                        mouse::Cursor::Available(position),
                        shell,
                    );
                } else {
                    // 落在不可滚动的小滚动区里：吞掉拖动，抬起时不误触点击。
                    self.mode = GestureMode::Consumed;
                    shell.capture_event();
                }
            }
            GestureMode::Scrolling {
                finger,
                candidate,
                last,
            } if *finger == id => {
                let delta = project_delta(*candidate, -(position - *last));
                *last = position;
                let scroll_target = candidate.target;
                self.dispatch_scroll_command(
                    scroll_target,
                    TouchScrollCommand::Follow { delta, at: now },
                    shell,
                    target,
                );
                shell.capture_event();
                shell.request_redraw();
            }
            GestureMode::MultiTouch {
                initial_distance,
                last_distance,
                initial_midpoint,
                accumulated_zoom,
                kind,
            } => {
                if self.active_fingers.len() < 2 {
                    shell.capture_event();
                    return;
                }
                let p0 = self.active_fingers[0].current;
                let p1 = self.active_fingers[1].current;
                let curr_dist = p0.distance(p1).max(1.0);
                let curr_mid = Point::new((p0.x + p1.x) * 0.5, (p0.y + p1.y) * 0.5);

                if *kind == MultiTouchKind::Undecided {
                    let ratio = curr_dist / (*initial_distance).max(1.0);
                    let dist_delta = (curr_dist - *initial_distance).abs();
                    let mid_dx = curr_mid.x - initial_midpoint.x;
                    let mid_dy = curr_mid.y - initial_midpoint.y;
                    let mid_dist = (mid_dx * mid_dx + mid_dy * mid_dy).sqrt();
                    if let Some(nav) = navigation {
                        if mid_dx.abs() >= TWO_FINGER_SWIPE_DISTANCE
                            && mid_dx.abs() > mid_dy.abs() * 1.8
                        {
                            *kind = MultiTouchKind::Swiped;
                            shell.publish(if mid_dx > 0.0 {
                                nav.back.clone()
                            } else {
                                nav.forward.clone()
                            });
                        }
                    }
                    if *kind == MultiTouchKind::Undecided
                        && ((dist_delta >= PINCH_ZOOM_SLOP && dist_delta > mid_dist * 1.25)
                            || (!(0.82..=1.22).contains(&ratio) && mid_dist < PINCH_ZOOM_SLOP))
                    {
                        *kind = MultiTouchKind::Pinch;
                    }
                }

                if *kind == MultiTouchKind::Pinch {
                    *accumulated_zoom *= curr_dist / (*last_distance).max(1.0);
                    let mut steps = 0i32;
                    while *accumulated_zoom >= PINCH_STEP_RATIO {
                        *accumulated_zoom /= PINCH_STEP_RATIO;
                        steps += 1;
                    }
                    while *accumulated_zoom <= 1.0 / PINCH_STEP_RATIO {
                        *accumulated_zoom *= PINCH_STEP_RATIO;
                        steps -= 1;
                    }
                    if steps != 0 {
                        let step_sign = if steps > 0 { 1.0 } else { -1.0 };
                        let avail = mouse::Cursor::Available(curr_mid);
                        target.update(
                            &Event::Keyboard(keyboard::Event::ModifiersChanged(
                                keyboard::Modifiers::CTRL,
                            )),
                            avail,
                            shell,
                        );
                        for _ in 0..steps.abs() {
                            target.update(
                                &Event::Mouse(mouse::Event::WheelScrolled {
                                    delta: mouse::ScrollDelta::Lines {
                                        x: 0.0,
                                        y: step_sign,
                                    },
                                }),
                                avail,
                                shell,
                            );
                        }
                        target.update(
                            &Event::Keyboard(keyboard::Event::ModifiersChanged(
                                self.real_modifiers,
                            )),
                            avail,
                            shell,
                        );
                    }
                }
                *last_distance = curr_dist;
                shell.capture_event();
            }
            _ => {
                shell.capture_event();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_finger_ended<Message>(
        &mut self,
        id: touch::Finger,
        position: Point,
        lost: bool,
        now: Instant,
        pointer_position: Option<&PointerPosition>,
        shell: &mut Shell<'_, Message>,
        target: &mut impl EventTarget<Message>,
    ) {
        self.active_fingers.retain(|finger| finger.id != id);

        match std::mem::replace(&mut self.mode, GestureMode::Idle) {
            GestureMode::NativeTouch => {
                let ev = if lost {
                    touch::Event::FingerLost { id, position }
                } else {
                    touch::Event::FingerLifted { id, position }
                };
                target.update(&Event::Touch(ev), mouse::Cursor::Available(position), shell);
                if !self.active_fingers.is_empty() {
                    self.mode = GestureMode::NativeTouch;
                }
            }
            GestureMode::DirectDrag { finger } if finger == id => {
                // 不强行 capture_event，保留底层控件实际的 Captured/Ignored 状态给窗口级释放处理。
                target.update(
                    &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    mouse::Cursor::Available(position),
                    shell,
                );
            }
            GestureMode::DirectDrag { finger } => {
                self.mode = GestureMode::DirectDrag { finger };
            }
            GestureMode::Pending {
                finger,
                start,
                stopped_momentum,
                grabbed_target,
                ..
            } if finger == id => {
                if lost || stopped_momentum {
                    if let Some(grabbed) = grabbed_target {
                        self.dispatch_scroll_command(
                            grabbed,
                            TouchScrollCommand::Release { at: now },
                            shell,
                            target,
                        );
                    }
                    shell.capture_event();
                } else {
                    record_pointer(pointer_position, start, now);
                    let avail = mouse::Cursor::Available(start);

                    let mut move_msgs = Vec::new();
                    let mut move_shell = Shell::new(&mut move_msgs);
                    target.update(
                        &Event::Mouse(mouse::Event::CursorMoved { position: start }),
                        avail,
                        &mut move_shell,
                    );
                    forward_shell_metadata(shell, &move_shell);
                    drop(move_shell);
                    for msg in move_msgs {
                        shell.publish(msg);
                    }

                    let mut press_msgs = Vec::new();
                    let mut press_shell = Shell::new(&mut press_msgs);
                    target.update(
                        &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                        avail,
                        &mut press_shell,
                    );
                    forward_shell_metadata(shell, &press_shell);
                    drop(press_shell);
                    for msg in press_msgs {
                        shell.publish(msg);
                    }

                    let mut release_msgs = Vec::new();
                    let mut release_shell = Shell::new(&mut release_msgs);
                    target.update(
                        &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                        avail,
                        &mut release_shell,
                    );
                    shell.merge(release_shell, std::convert::identity);
                }
            }
            GestureMode::Pending {
                finger,
                start,
                started_at,
                stopped_momentum,
                grabbed_target,
                candidates,
            } => {
                self.mode = GestureMode::Pending {
                    finger,
                    start,
                    started_at,
                    stopped_momentum,
                    grabbed_target,
                    candidates,
                };
            }
            GestureMode::Scrolling { finger, candidate, .. } if finger == id => {
                self.dispatch_scroll_command(
                    candidate.target,
                    TouchScrollCommand::Release { at: now },
                    shell,
                    target,
                );
                shell.capture_event();
                shell.request_redraw();
            }
            GestureMode::Scrolling {
                finger,
                candidate,
                last,
            } => {
                self.mode = GestureMode::Scrolling {
                    finger,
                    candidate,
                    last,
                };
            }
            GestureMode::LongPressed | GestureMode::Consumed => {
                if !self.active_fingers.is_empty() {
                    self.mode = GestureMode::Consumed;
                }
                shell.capture_event();
            }
            GestureMode::MultiTouch {
                initial_distance,
                last_distance,
                initial_midpoint,
                accumulated_zoom,
                kind,
            } => {
                if !self.active_fingers.is_empty() {
                    self.mode = GestureMode::MultiTouch {
                        initial_distance,
                        last_distance,
                        initial_midpoint,
                        accumulated_zoom,
                        kind,
                    };
                }
                shell.capture_event();
            }
            GestureMode::Idle => {}
        }
    }

    fn dispatch_scroll_command<Message>(
        &mut self,
        scroll_target: ScrollTargetKind,
        command: TouchScrollCommand,
        shell: &mut Shell<'_, Message>,
        target: &mut impl EventTarget<Message>,
    ) {
        match scroll_target {
            ScrollTargetKind::Slot(ordinal) => {
                let mut op = SlotDispatchOp::new(ordinal, command);
                target.operate(&mut op);
                // 槽位在任意事件入口都会先消费 pending 并立即返回，不发合成 RedrawRequested
                // 以免误触发无关动画、PointerTracker 或终端 IME。
                target.update(
                    &Event::Touch(touch::Event::FingerMoved {
                        id: touch::Finger(0),
                        position: Point::ORIGIN,
                    }),
                    mouse::Cursor::Unavailable,
                    shell,
                );
            }
            ScrollTargetKind::Plain(ordinal) => {
                if self.plain_target != Some(ordinal) {
                    self.plain_touch.stop();
                    self.plain_target = Some(ordinal);
                }
                match command {
                    TouchScrollCommand::Grab => {
                        self.plain_touch.grab();
                    }
                    TouchScrollCommand::Follow { delta, at } => {
                        let mut op = PlainScrollOp {
                            target_ordinal: ordinal,
                            current_ordinal: 0,
                            action: Some(PlainAction::Follow {
                                touch: &mut self.plain_touch,
                                delta,
                                at,
                            }),
                        };
                        target.operate(&mut op);
                    }
                    TouchScrollCommand::Release { at } => {
                        self.plain_touch.release(at);
                    }
                }
                if let Some(next) = self.plain_touch.next_redraw() {
                    shell.request_redraw_at(next);
                }
            }
        }
    }
}

fn forward_shell_metadata<Message>(dst: &mut Shell<'_, Message>, src: &Shell<'_, Message>) {
    dst.request_redraw_at(src.redraw_request());
    if src.is_layout_invalid() {
        dst.invalidate_layout();
    }
    if src.are_widgets_invalid() {
        dst.invalidate_widgets();
    }
    dst.request_input_method(src.input_method());
}

fn slot_contains_scrollable(slot_bounds: Rectangle, scrollable_bounds: Rectangle) -> bool {
    const EPSILON: f32 = 2.0;
    scrollable_bounds.x >= slot_bounds.x - EPSILON
        && scrollable_bounds.y >= slot_bounds.y - EPSILON
        && scrollable_bounds.x + scrollable_bounds.width
            <= slot_bounds.x + slot_bounds.width + EPSILON
        && scrollable_bounds.y + scrollable_bounds.height
            <= slot_bounds.y + slot_bounds.height + EPSILON
}

fn record_pointer(pointer_position: Option<&PointerPosition>, position: Point, now: Instant) {
    if let Some(tracked) = pointer_position {
        tracked.set(Some(position));
        tracked.motion().record(now);
    }
}

fn axis_allows(axis: SmoothScrollAxis) -> (bool, bool) {
    match axis {
        SmoothScrollAxis::Vertical | SmoothScrollAxis::VerticalIgnoringShift => (false, true),
        SmoothScrollAxis::Horizontal | SmoothScrollAxis::HorizontalFromPrimaryWheel => (true, false),
        SmoothScrollAxis::Both => (true, true),
    }
}

fn choose_scroll_target(candidates: &[ScrollCandidate], drag: Vector) -> Option<ScrollCandidate> {
    let prefer_horizontal = drag.x.abs() > drag.y.abs();
    // 第一轮：优先主方向可滚的最内层候选区。
    for &candidate in candidates {
        let (allow_x, allow_y) = axis_allows(candidate.axis);
        let can_primary = if prefer_horizontal {
            allow_x && candidate.can_x
        } else {
            allow_y && candidate.can_y
        };
        if can_primary {
            return Some(candidate);
        }
    }
    // 第二轮：斜向划动且次方向分量的移动已足够明显时，匹配能滚次方向的候选区。
    let secondary_significant = if prefer_horizontal {
        drag.y.abs() > TOUCH_SLOP * 0.5
    } else {
        drag.x.abs() > TOUCH_SLOP * 0.5
    };
    if !secondary_significant {
        return None;
    }
    for &candidate in candidates {
        let (allow_x, allow_y) = axis_allows(candidate.axis);
        let can_secondary = if prefer_horizontal {
            allow_y && candidate.can_y
        } else {
            allow_x && candidate.can_x
        };
        if can_secondary {
            return Some(candidate);
        }
    }
    None
}

fn project_delta(candidate: ScrollCandidate, delta: Vector) -> Vector {
    let (allow_x, allow_y) = axis_allows(candidate.axis);
    Vector::new(
        if allow_x && candidate.can_x {
            delta.x
        } else {
            0.0
        },
        if allow_y && candidate.can_y {
            delta.y
        } else {
            0.0
        },
    )
}

#[cfg(test)]
#[path = "touch_tests.rs"]
mod tests;
