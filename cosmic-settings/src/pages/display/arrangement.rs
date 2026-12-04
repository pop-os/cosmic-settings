// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: MPL-2.0

use cosmic::Renderer;
use cosmic::iced::core::renderer::Quad;
use cosmic::iced::core::widget::{Tree, tree};
use cosmic::iced::core::{
    self as core, Border, Clipboard, Element, Layout, Length, Point, Rectangle,
    Renderer as IcedRenderer, Shell, Size, Widget, alignment, keyboard, layout, mouse, renderer,
    text, touch, window,
};
use cosmic::widget::segmented_button::{self, SingleSelectModel};
use cosmic_randr_shell::{self as randr, OutputKey};
use randr::Transform;
use std::time::{Duration, Instant};

const UNIT_PIXELS: f32 = 12.0;
const VERTICAL_OVERHEAD: f32 = 1.5;
const VERTICAL_DISPLAY_OVERHEAD: f32 = 4.0;
/// Dropped this close (canvas px) to the snapped spot, a display snaps to the edge;
/// further away it stays where it was dropped.
const SNAP_DISTANCE: f32 = 24.0;

/// Placement of a dragged display, by connector name (see `State::dragging`).
pub type OnPlacementFunc<Message> = Box<dyn Fn(String, i32, i32) -> Message>;
pub type OnSelectFunc<Message> = Box<dyn Fn(segmented_button::Entity) -> Message>;

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum Pan {
    Left,
    Right,
}

#[must_use]
#[derive(derive_setters::Setters)]
pub struct Arrangement<'a, Message> {
    #[setters(skip)]
    list: &'a randr::List,
    #[setters(skip)]
    tab_model: &'a SingleSelectModel,
    #[setters(skip)]
    on_pan: Option<Box<dyn Fn(Pan) -> Message>>,
    #[setters(skip)]
    on_placement: Option<OnPlacementFunc<Message>>,
    #[setters(skip)]
    on_select: Option<OnSelectFunc<Message>>,
    width: Length,
    height: Length,
}

impl<'a, Message> Arrangement<'a, Message> {
    pub fn new(list: &'a randr::List, tab_model: &'a SingleSelectModel) -> Self {
        Self {
            list,
            tab_model,
            on_pan: None,
            on_placement: None,
            on_select: None,
            width: Length::Shrink,
            height: Length::Shrink,
        }
    }

    pub fn on_pan(mut self, on_pan: impl Fn(Pan) -> Message + 'static) -> Self {
        self.on_pan = Some(Box::new(on_pan));
        self
    }

    pub fn on_placement(
        mut self,
        on_placement: impl Fn(String, i32, i32) -> Message + 'static,
    ) -> Self {
        self.on_placement = Some(Box::new(on_placement));
        self
    }

    pub fn on_select(
        mut self,
        on_select: impl Fn(segmented_button::Entity) -> Message + 'static,
    ) -> Self {
        self.on_select = Some(Box::new(on_select));
        self
    }
}

impl<Message: Clone> Widget<Message, cosmic::Theme, Renderer> for Arrangement<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        // Determine the max display dimensions, and the total display area utilized.
        let mut total_height = 0;
        let mut max_dimensions = (0, 0);
        let mut display_area = (0, 0);

        for output in self.list.outputs.values() {
            if !output.enabled {
                continue;
            }

            let Some(mode_key) = output.current else {
                continue;
            };

            let Some(mode) = self.list.modes.get(mode_key) else {
                continue;
            };

            let (mut width, mut height) = if output.transform.is_none_or(is_landscape) {
                (mode.size.0, mode.size.1)
            } else {
                (mode.size.1, mode.size.0)
            };

            // Scale dimensions of the display with the output scale.
            width = (width as f64 / output.scale) as u32;
            height = (height as f64 / output.scale) as u32;

            max_dimensions.0 = max_dimensions.0.max(width);
            max_dimensions.1 = max_dimensions.1.max(height);

            display_area.0 = display_area.0.max(width as i32 + output.position.0);
            display_area.1 = display_area.1.max(height as i32 + output.position.1);

            total_height = total_height.max(height as i32 + output.position.1);
        }

        let state = tree.state.downcast_mut::<State>();

        // Scale: by default the whole arrangement fits the visible width (the fixed 1:12
        // scale put a many-screen layout far off the edge, with no way to see it all).
        // Never larger than the original 1:12. Ctrl+scroll over it, or the -/+ buttons
        // (hold to keep zooming), zoom in; Home fits it all again.
        let natural_w = (max_dimensions.0 as f32 * 2.0) + display_area.0 as f32;
        let fit = if state.viewport_w > 100.0 {
            natural_w / (state.viewport_w - 24.0)
        } else {
            UNIT_PIXELS
        };
        state.unit = (fit.max(UNIT_PIXELS) / state.zoom.max(1.0)).max(2.0);
        let unit = state.unit;

        state.max_dimensions = (max_dimensions.0 as f32 / unit, total_height as f32 / unit);

        let width = natural_w / unit;
        let height = total_height as f32 * VERTICAL_OVERHEAD / unit;

        let limits = limits
            .width(Length::Fixed(width))
            .height(Length::Fixed(height));

        let size = limits.resolve(width, height, Size::ZERO);

        layout::Node::new(size)
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &cosmic::iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();

        {
            let state = tree.state.downcast_mut::<State>();
            // The scroller shrinks to the content, so the visible width only says how much
            // room there is when the content overflows it (or when more room appears).
            // Refitting to a width that merely equals the content would shrink it every pass.
            let overflow = bounds.width > viewport.width + 1.0;
            if (overflow && (viewport.width - state.viewport_w).abs() > 1.0)
                || viewport.width > state.viewport_w + 1.0
            {
                state.viewport_w = viewport.width;
                shell.invalidate_layout();
                shell.request_redraw();
            }
        }

        match event {
            core::Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                tree.state.downcast_mut::<State>().ctrl = modifiers.control();
            }

            // Hold-to-zoom: while a +/- button is held, step the zoom every frame after a
            // short delay, like a key repeat.
            core::Event::Window(window::Event::RedrawRequested(now)) => {
                let state = tree.state.downcast_mut::<State>();
                if let Some((zoom_in, next)) = state.holding {
                    if *now >= next {
                        state.zoom =
                            (state.zoom * if zoom_in { 1.06 } else { 1.0 / 1.06 }).clamp(1.0, 8.0);
                        state.holding = Some((zoom_in, *now + Duration::from_millis(30)));
                        shell.invalidate_layout();
                    }
                    shell.request_redraw();
                }
            }

            core::Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                // Ctrl+scroll over the arrangement zooms it; plain scroll scrolls the page.
                let state = tree.state.downcast_mut::<State>();
                if state.ctrl && cursor.position_over(*viewport).is_some() && cursor.is_over(bounds)
                {
                    let steps = match delta {
                        mouse::ScrollDelta::Lines { y, .. } => *y,
                        mouse::ScrollDelta::Pixels { y, .. } => *y / 40.0,
                    };
                    state.zoom = (state.zoom * 1.15f32.powf(steps)).clamp(1.0, 8.0);
                    shell.invalidate_layout();
                    shell.request_redraw();
                    shell.capture_event();
                }
            }

            core::Event::Mouse(mouse::Event::CursorMoved { position, .. })
            | core::Event::Touch(touch::Event::FingerMoved { position, .. }) => {
                let state = tree.state.downcast_mut::<State>();

                // The list may have been reloaded since the drag began (keys are reassigned),
                // so find the dragged display by name; drop the drag if it is gone.
                if let Some((name, _)) = &state.dragging
                    && output_key_for(self.list, name).is_none()
                {
                    state.dragging = None;
                }
                if let Some((name, region)) = state.dragging.as_mut() {
                    let output_key = output_key_for(self.list, name).unwrap();
                    // Pan only when the arrangement is wider than what is visible, and measure
                    // the edges from the visible area: measured from the widget's own x (which
                    // goes negative once scrolled), every drag step panned again and the
                    // screens slid away under the pointer.
                    if let Some(ref mut on_pan) = self.on_pan
                        && bounds.width > viewport.width + 1.0
                    {
                        if viewport.x + viewport.width - 60.0 < position.x {
                            shell.publish(on_pan(Pan::Right));
                        } else if viewport.x + 60.0 > position.x {
                            shell.publish(on_pan(Pan::Left));
                        }
                    }

                    if let Some(inner_position) = cursor.position() {
                        // The display follows the pointer freely while dragged; `region` is
                        // where it will snap to on release (shown as an outline), so a display
                        // can be pulled away from an edge instead of being held against it.
                        state.free = Some(Rectangle {
                            x: inner_position.x - state.offset.0,
                            y: inner_position.y - state.offset.1,
                            ..*region
                        });
                        update_dragged_region(
                            self.tab_model,
                            self.list,
                            &bounds,
                            output_key,
                            region,
                            state.max_dimensions,
                            state.unit,
                            (
                                inner_position.x - state.offset.0,
                                inner_position.y - state.offset.1,
                            ),
                        );

                        // Where it lands on release: the snapped spot when dropped close
                        // to an edge, else exactly where it was dropped (if that overlaps
                        // nothing).
                        if let Some(free) = state.free {
                            let near = (free.x - region.x).abs().max((free.y - region.y).abs())
                                <= SNAP_DISTANCE;
                            let clear = display_regions(
                                self.tab_model,
                                self.list,
                                &bounds,
                                state.max_dimensions,
                                state.unit,
                            )
                            .all(|(k, r)| k == output_key || !r.intersects(&free));
                            state.landing = Some(if near || !clear { *region } else { free });
                        }

                        shell.capture_event();
                        shell.request_redraw();
                    }
                }
            }

            core::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            | core::Event::Touch(touch::Event::FingerPressed { .. }) => {
                if let Some(position) = cursor.position() {
                    let state = tree.state.downcast_mut::<State>();
                    // Zoom buttons in the visible top-right corner: -, +, fit.
                    for (i, button) in zoom_buttons(&bounds, viewport).iter().enumerate() {
                        if button.contains(position) {
                            // One step now; holding keeps zooming after 350 ms.
                            state.zoom = match i {
                                0 => state.zoom / 1.25,
                                1 => state.zoom * 1.25,
                                _ => 1.0,
                            }
                            .clamp(1.0, 8.0);
                            state.holding = (i < 2)
                                .then(|| (i == 1, Instant::now() + Duration::from_millis(350)));
                            shell.invalidate_layout();
                            shell.request_redraw();
                            shell.capture_event();
                            return;
                        }
                    }
                    if let Some((output_key, output_region)) = display_region_hovers(
                        self.tab_model,
                        self.list,
                        &bounds,
                        state.max_dimensions,
                        state.unit,
                        position,
                    ) {
                        state.drag_from = position;
                        state.offset = (position.x - output_region.x, position.y - output_region.y);
                        let name = self
                            .list
                            .outputs
                            .get(output_key)
                            .map(|o| o.name.clone())
                            .unwrap_or_default();
                        state.dragging = Some((name, output_region));
                        shell.capture_event();
                    }
                }
            }

            core::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
            | core::Event::Touch(touch::Event::FingerLifted { .. }) => {
                let state = tree.state.downcast_mut::<State>();
                if state.holding.take().is_some() {
                    shell.capture_event();
                    return;
                }
                state.free = None;
                let landing = state.landing.take();
                if let Some((name, region)) = state.dragging.take() {
                    let region = landing.unwrap_or(region);
                    let Some(output_key) = output_key_for(self.list, &name) else {
                        shell.capture_event();
                        return;
                    };
                    if let Some(position) = cursor.position()
                        && position.distance(state.drag_from) < 4.0
                    {
                        if let Some(ref on_select) = self.on_select {
                            for id in self.tab_model.iter() {
                                if let Some(&key) = self.tab_model.data::<OutputKey>(id)
                                    && key == output_key
                                {
                                    shell.publish(on_select(id));
                                }
                            }
                        }

                        shell.capture_event();
                        return;
                    }

                    if let Some(ref on_placement) = self.on_placement {
                        shell.publish(on_placement(
                            name,
                            ((region.x - state.max_dimensions.0 - bounds.x) * state.unit).round()
                                as i32,
                            ((region.y
                                - (state.max_dimensions.1 / VERTICAL_DISPLAY_OVERHEAD)
                                - bounds.y)
                                * state.unit)
                                .round() as i32,
                        ));
                    }

                    shell.capture_event();
                }
            }

            _ => (),
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();

        for (_output_key, region) in display_regions(
            self.tab_model,
            self.list,
            &bounds,
            state.max_dimensions,
            state.unit,
        ) {
            if cursor.is_over(region) {
                return mouse::Interaction::Grab;
            }
        }

        mouse::Interaction::Idle
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &cosmic::Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State>();

        let bounds = layout.bounds();
        let theme = cosmic::theme::active();
        let cosmic_theme = theme.cosmic();

        let border_color = cosmic_theme.palette.neutral_7;

        let active_key = self.tab_model.active_data::<OutputKey>();

        for (id, (output_key, mut region)) in display_regions(
            self.tab_model,
            self.list,
            &bounds,
            state.max_dimensions,
            state.unit,
        )
        .enumerate()
        {
            // If the output is being dragged, show its dragged position instead.
            if let Some((dragged_name, dragged_region)) = &state.dragging
                && self
                    .list
                    .outputs
                    .get(output_key)
                    .is_some_and(|o| &o.name == dragged_name)
            {
                // Outline where it will land, then draw the display itself under the pointer.
                renderer.fill_quad(
                    Quad {
                        bounds: state.landing.unwrap_or(*dragged_region),
                        border: Border {
                            color: cosmic_theme.accent_color().into(),
                            radius: 4.0.into(),
                            width: 2.0,
                        },
                        shadow: Default::default(),
                        snap: true,
                    },
                    core::Background::Color(core::Color::TRANSPARENT),
                );
                let dragged_region = state.free.unwrap_or(*dragged_region);
                region = dragged_region;
            }

            let (background, border_color) = if Some(&output_key) == active_key {
                let mut border_color = border_color;
                border_color.alpha = 0.4;

                (cosmic_theme.accent_color(), border_color)
            } else {
                (cosmic_theme.palette.neutral_4, border_color)
            };

            renderer.fill_quad(
                Quad {
                    bounds: region,
                    border: Border {
                        color: border_color.into(),
                        radius: 4.0.into(),
                        width: 3.0,
                    },
                    shadow: Default::default(),
                    snap: true,
                },
                core::Background::Color(background.into()),
            );

            let id_bounds = Rectangle {
                x: region.x + (region.width / 2.0 - 36.0),
                y: region.y + (region.height / 2.0 - 23.0),
                width: 72.0,
                height: 46.0,
            };

            renderer.fill_quad(
                Quad {
                    bounds: id_bounds,
                    border: Border {
                        radius: 30.0.into(),
                        ..Default::default()
                    },
                    shadow: Default::default(),
                    snap: true,
                },
                core::Background::Color(cosmic_theme.palette.neutral_1.into()),
            );

            core::text::Renderer::fill_text(
                renderer,
                core::Text {
                    content: itoa::Buffer::new().format(id + 1).to_string(),
                    size: core::Pixels(24.0),
                    line_height: core::text::LineHeight::Relative(1.2),
                    font: cosmic::font::bold(),
                    bounds: id_bounds.size(),
                    align_x: text::Alignment::Center,
                    align_y: alignment::Vertical::Center,
                    shaping: text::Shaping::Basic,
                    wrapping: text::Wrapping::Word,
                    ellipsize: text::Ellipsize::None,
                },
                core::Point {
                    x: id_bounds.center_x(),
                    y: id_bounds.center_y(),
                },
                cosmic_theme.palette.neutral_10.into(),
                *viewport,
            );
        }

        // Zoom buttons, drawn last so they sit above the displays.
        for (button, label) in zoom_buttons(&bounds, viewport)
            .iter()
            .zip(["\u{2212}", "+", "Home"])
        {
            renderer.fill_quad(
                Quad {
                    bounds: *button,
                    border: Border {
                        color: border_color.into(),
                        radius: 8.0.into(),
                        width: 1.0,
                    },
                    shadow: Default::default(),
                    snap: true,
                },
                core::Background::Color(cosmic_theme.palette.neutral_2.into()),
            );
            core::text::Renderer::fill_text(
                renderer,
                core::Text {
                    content: label.to_string(),
                    size: core::Pixels(if label == "Home" { 13.0 } else { 18.0 }),
                    line_height: core::text::LineHeight::Relative(1.0),
                    font: cosmic::font::bold(),
                    bounds: button.size(),
                    align_x: text::Alignment::Center,
                    align_y: alignment::Vertical::Center,
                    shaping: text::Shaping::Basic,
                    wrapping: text::Wrapping::None,
                    ellipsize: text::Ellipsize::None,
                },
                Point {
                    x: button.center_x(),
                    y: button.center_y(),
                },
                cosmic_theme.palette.neutral_10.into(),
                *viewport,
            );
        }
    }
}

/// The zoom buttons (-, +, home) in the top-right corner of the visible part of the
/// arrangement, so they stay in view when it is zoomed and scrolled.
fn zoom_buttons(bounds: &Rectangle, viewport: &Rectangle) -> [Rectangle; 3] {
    let (h, gap) = (28.0, 6.0);
    let widths = [34.0f32, 34.0, 52.0];
    let right = viewport.x + viewport.width.min(bounds.width) - 8.0;
    let y = bounds.y.max(viewport.y) + 8.0;
    let mut x = right - widths.iter().sum::<f32>() - gap * 2.0;
    widths.map(|w| {
        let r = Rectangle {
            x,
            y,
            width: w,
            height: h,
        };
        x += w + gap;
        r
    })
}

impl<'a, Message: 'static + Clone> From<Arrangement<'a, Message>> for cosmic::Element<'a, Message> {
    fn from(display_positioner: Arrangement<'a, Message>) -> Self {
        Element::new(display_positioner)
    }
}

struct State {
    drag_from: Point,
    /// The display being dragged, by connector name. Not by `OutputKey`: the page reloads
    /// its list after every display change and the keys are handed out again, so a key
    /// kept across a reload pointed at another display, and that one got moved.
    dragging: Option<(String, Rectangle)>,
    /// Where the dragged display is drawn: under the pointer, unsnapped.
    free: Option<Rectangle>,
    /// Where the dragged display lands on release (snapped near an edge, else free).
    landing: Option<Rectangle>,
    offset: (f32, f32),
    max_dimensions: (f32, f32),
    /// Desktop pixels per canvas pixel (was the constant UNIT_PIXELS).
    unit: f32,
    /// Width of the visible area, for fitting the arrangement into it.
    viewport_w: f32,
    /// Zoom factor (Ctrl+scroll over the arrangement, or the -/+ buttons), 1 = all in view.
    zoom: f32,
    ctrl: bool,
    /// A -/+ button held down: zooming in?, and when the next step is due.
    holding: Option<(bool, Instant)>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            drag_from: Point::default(),
            dragging: None,
            free: None,
            landing: None,
            offset: (0.0, 0.0),
            max_dimensions: (0.0, 0.0),
            unit: UNIT_PIXELS,
            viewport_w: 0.0,
            zoom: 1.0,
            ctrl: false,
            holding: None,
        }
    }
}

/// The current key of the display with this connector name.
fn output_key_for(list: &randr::List, name: &str) -> Option<OutputKey> {
    list.outputs
        .iter()
        .find(|(_, o)| o.name == name)
        .map(|(k, _)| k)
}

/// Iteratively calculate display regions for each display output in the list.
fn display_regions<'a>(
    model: &'a SingleSelectModel,
    list: &'a randr::List,
    bounds: &'a Rectangle,
    max_dimensions: (f32, f32),
    unit: f32,
) -> impl Iterator<Item = (OutputKey, Rectangle)> + 'a {
    model
        .iter()
        .filter_map(move |id| model.data::<OutputKey>(id))
        .filter_map(move |&key| {
            let output = list.outputs.get(key)?;

            if !output.enabled {
                return None;
            }

            let mode_key = output.current?;

            let mode = list.modes.get(mode_key)?;

            let (mut width, mut height) = (
                (mode.size.0 as f32 / output.scale as f32) / unit,
                (mode.size.1 as f32 / output.scale as f32) / unit,
            );

            (width, height) = if output.transform.is_none_or(is_landscape) {
                (width, height)
            } else {
                (height, width)
            };

            Some((
                key,
                Rectangle {
                    width,
                    height,
                    x: max_dimensions.0 + bounds.x + (output.position.0 as f32) / unit,
                    y: (max_dimensions.1 / VERTICAL_DISPLAY_OVERHEAD)
                        + bounds.y
                        + (output.position.1 as f32) / unit,
                },
            ))
        })
}

fn display_region_hovers(
    model: &SingleSelectModel,
    list: &randr::List,
    bounds: &Rectangle,
    max_dimensions: (f32, f32),
    unit: f32,
    point: Point,
) -> Option<(OutputKey, Rectangle)> {
    // Topmost first: displays are drawn in this order, so a later one covers an earlier one
    // where they meet, and the click belongs to the one that is visible there.
    let regions: Vec<_> = display_regions(model, list, bounds, max_dimensions, unit).collect();
    regions
        .into_iter()
        .rev()
        .find(|(_, region)| region.contains(point))
}

/// Updates a display's region, preventing coordinates from overlapping with existing displays.
fn update_dragged_region(
    model: &SingleSelectModel,
    list: &randr::List,
    bounds: &Rectangle,
    output: OutputKey,
    region: &mut Rectangle,
    max_dimensions: (f32, f32),
    unit: f32,
    (x, y): (f32, f32),
) {
    let mut dragged_region = Rectangle { x, y, ..*region };

    let mut nearest = f32::MAX;
    let mut nearest_region = Rectangle::default();
    let mut nearest_side = NearestSide::East;

    // Find the nearest adjacent display to the dragged display.
    for (other_output, other_region) in display_regions(model, list, bounds, max_dimensions, unit) {
        if other_output == output {
            continue;
        }

        let center = dragged_region.center();

        let eastward = distance(east_point(&other_region), center) * 1.25;
        let westward = distance(west_point(&other_region), center) * 1.25;
        let northward = distance(north_point(&other_region), center);
        let southward = distance(south_point(&other_region), center);

        let mut nearer = false;

        if nearest > eastward {
            (nearest, nearest_side, nearer) = (eastward, NearestSide::East, true);
        }

        if nearest > westward {
            (nearest, nearest_side, nearer) = (westward, NearestSide::West, true);
        }

        if nearest > northward {
            (nearest, nearest_side, nearer) = (northward, NearestSide::North, true);
        }

        if nearest > southward {
            (nearest, nearest_side, nearer) = (southward, NearestSide::South, true);
        }

        if nearer {
            nearest_region = other_region;
        }
    }

    // Attach dragged display to nearest adjacent display.
    match nearest_side {
        NearestSide::East => {
            dragged_region.x = nearest_region.x - dragged_region.width;
            dragged_region.y = dragged_region
                .y
                .max(nearest_region.y - dragged_region.height + 8.0)
                .min(nearest_region.y + nearest_region.height - 8.0);
        }

        NearestSide::North => {
            dragged_region.y = nearest_region.y - dragged_region.height;
            dragged_region.x = dragged_region
                .x
                .max(nearest_region.x - dragged_region.width + 8.0)
                .min(nearest_region.x + nearest_region.width - 8.0);
        }

        NearestSide::West => {
            dragged_region.x = nearest_region.x + nearest_region.width;
            dragged_region.y = dragged_region
                .y
                .max(nearest_region.y - dragged_region.height + 8.0)
                .min(nearest_region.y + nearest_region.height - 8.0);
        }

        NearestSide::South => {
            dragged_region.y = nearest_region.y + nearest_region.height;
            dragged_region.x = dragged_region
                .x
                .max(nearest_region.x - dragged_region.width + 8.0)
                .min(nearest_region.x + nearest_region.width - 8.0);
        }
    }

    // Snap-align on x-axis when alignment is near.
    if (dragged_region.x - nearest_region.x).abs() <= 8.0 {
        dragged_region.x = nearest_region.x;
    }

    // Snap-align on x-axis when alignment is near bottom edge.
    if ((dragged_region.x + dragged_region.width) - (nearest_region.x + nearest_region.width)).abs()
        <= 8.0
    {
        dragged_region.x = nearest_region.x + nearest_region.width - dragged_region.width;
    }

    // Snap-align on y-axis when alignment is near.
    if (dragged_region.y - nearest_region.y).abs() <= 8.0 {
        dragged_region.y = nearest_region.y;
    }

    // Snap-align on y-axis when alignment is near bottom edge.
    if ((dragged_region.y + dragged_region.height) - (nearest_region.y + nearest_region.height))
        .abs()
        <= 8.0
    {
        dragged_region.y = nearest_region.y + nearest_region.height - dragged_region.height;
    }

    // Prevent display from overlapping with other displays.
    for (other_output, other_region) in display_regions(model, list, bounds, max_dimensions, unit) {
        if other_output == output {
            continue;
        }

        if other_region.intersects(&dragged_region) {
            return;
        }
    }

    *region = dragged_region;
}

fn is_landscape(transform: Transform) -> bool {
    matches!(
        transform,
        Transform::Normal | Transform::Rotate180 | Transform::Flipped | Transform::Flipped180
    )
}

#[derive(Debug)]
enum NearestSide {
    East,
    North,
    South,
    West,
}

fn distance(a: Point, b: Point) -> f32 {
    ((b.x - a.x).powf(2.0) + (b.y - a.y).powf(2.0)).sqrt()
}

fn east_point(r: &Rectangle) -> Point {
    Point {
        x: r.x,
        y: r.center_y(),
    }
}

fn north_point(r: &Rectangle) -> Point {
    Point {
        x: r.center_x(),
        y: r.y,
    }
}

fn west_point(r: &Rectangle) -> Point {
    Point {
        x: r.x + r.width,
        y: r.center_y(),
    }
}

fn south_point(r: &Rectangle) -> Point {
    Point {
        x: r.center_x(),
        y: r.y + r.height,
    }
}
