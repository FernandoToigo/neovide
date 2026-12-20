pub mod animation_utils;
pub mod box_drawing;
pub mod cursor_renderer;
pub mod fonts;
pub mod grid_renderer;
pub mod opengl;
pub mod panel_shadow;
pub mod profiler;
pub mod progress_bar;
mod rendered_layer;
pub mod rendered_window;
mod vsync;

#[cfg(target_os = "windows")]
pub mod d3d;

#[cfg(target_os = "macos")]
mod metal;

use std::cmp::Ordering;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::rc::Rc;
use std::sync::Arc;

use cursor_renderer::CursorRenderer;
pub use fonts::caching_shaper::CachingShaper;
pub use grid_renderer::GridRenderer;
use itertools::Itertools;
use progress_bar::ProgressBar;
use progress_bar::ProgressBarSettings;
pub use rendered_window::RenderedWindow;
use rendered_window::ScrollbarStyle;
pub use rendered_window::WindowDrawCommand;
pub use rendered_window::WindowDrawDetails;
use skia_safe::Canvas;
use skia_safe::Color4f;
use skia_safe::Paint;
use skia_safe::gpu::FlushError;
#[cfg(feature = "profiling")]
use skia_safe::graphics::font_cache_count_limit;
#[cfg(feature = "profiling")]
use skia_safe::graphics::font_cache_count_used;
#[cfg(feature = "profiling")]
use skia_safe::graphics::font_cache_limit;
#[cfg(feature = "profiling")]
use skia_safe::graphics::font_cache_used;
#[cfg(feature = "profiling")]
use skia_safe::graphics::resource_cache_single_allocation_byte_limit;
#[cfg(feature = "profiling")]
use skia_safe::graphics::resource_cache_total_bytes_limit;
#[cfg(feature = "profiling")]
use skia_safe::graphics::resource_cache_total_bytes_used;
pub use vsync::VSync;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::EventLoopProxy;
use winit::window::Window;
use winit::window::WindowAttributes;

use self::fonts::font_options::FontOptions;
use crate::WindowSettings;
use crate::bridge::EditorMode;
use crate::bridge::StartupMessage;
use crate::cmd_line::CmdLineSettings;
use crate::editor::Cursor;
#[cfg(target_os = "macos")]
use crate::editor::ScrollbarSnapshot;
use crate::editor::Style;
use crate::editor::WindowType;
#[cfg(feature = "gpu_profiling")]
use crate::profiling::GpuCtx;
use crate::profiling::tracy_create_gpu_context;
use crate::profiling::tracy_named_frame;
#[cfg(feature = "profiling")]
use crate::profiling::tracy_plot;
use crate::profiling::tracy_zone;
use crate::renderer::fonts::font_options::PixelGeometry;
use crate::renderer::panel_shadow::draw_panel_shadows;
use crate::renderer::rendered_layer::FloatingLayer;
use crate::renderer::rendered_layer::group_windows;
use crate::renderer::rendered_window::BASE_GRID_ID;
use crate::settings::*;
use crate::units::GridPos;
use crate::units::GridRect;
use crate::units::GridScale;
use crate::units::GridSize;
use crate::units::PixelPos;
use crate::units::PixelRect;
use crate::units::to_skia_rect;
use crate::window::EventPayload;
use crate::window::GridVAlign;
use crate::window::ShouldRender;

const MESSAGE_SELECTION_ALPHA: f32 = 0.35;
const STARTUP_MESSAGE_LIMIT: usize = 4;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MessageSelection {
    pub grid_id: u64,
    pub start: GridPos<u32>,
    pub end: GridPos<u32>,
}

#[cfg(feature = "profiling")]
fn plot_skia_cache() {
    tracy_plot!("font_cache_limit", font_cache_limit() as f64);
    tracy_plot!("font_cache_used", font_cache_used() as f64);
    tracy_plot!("font_cache_count_used", font_cache_count_used() as f64);
    tracy_plot!("font_cache_count_limit", font_cache_count_limit() as f64);
    tracy_plot!("resource_cache_total_bytes_used", resource_cache_total_bytes_used() as f64);
    tracy_plot!("resource_cache_total_bytes_limit", resource_cache_total_bytes_limit() as f64);
    tracy_plot!(
        "resource_cache_single_allocation_byte_limit",
        resource_cache_single_allocation_byte_limit().unwrap_or_default() as f64
    );
}

#[derive(SettingGroup, Clone)]
pub struct RendererSettings {
    position_animation_length: f32,
    scroll_animation_length: f32,
    scroll_animation_far_lines: u32,
    fill_bottom_background: bool,
    floating_blur: bool,
    floating_blur_amount_x: f32,
    floating_blur_amount_y: f32,
    floating_shadow: bool,
    floating_z_height: f32,
    floating_corner_radius: f32,
    light_angle_degrees: f32,
    light_radius: f32,
    debug_renderer: bool,
    profiler: bool,
    underline_stroke_scale: f32,
    text_gamma: f32,
    text_contrast: f32,
    experimental_layer_grouping: bool,
    pixel_geometry: PixelGeometry,
    /// Draws a scrollbar thumb at the right edge of each window. It moves with the scroll
    /// animation.
    scrollbar: bool,
    /// The width of the scrollbar thumb, in logical pixels.
    scrollbar_width: f32,
    /// The opacity of the scrollbar thumb, which has the default foreground colour.
    scrollbar_opacity: f32,
    /// The width of the line where the shadow of a panel starts, in logical pixels. 0 draws no
    /// line.
    panel_shadow_line_width: f32,
    /// The opacity of that line, which is black.
    panel_shadow_line_opacity: f32,
}

impl Default for RendererSettings {
    fn default() -> Self {
        Self {
            position_animation_length: 0.15,
            scroll_animation_length: 0.3,
            scroll_animation_far_lines: 1,
            fill_bottom_background: false,
            floating_blur: true,
            floating_blur_amount_x: 2.0,
            floating_blur_amount_y: 2.0,
            floating_shadow: true,
            floating_z_height: 10.,
            floating_corner_radius: 0.0,
            light_angle_degrees: 45.,
            light_radius: 5.,
            debug_renderer: false,
            profiler: false,
            underline_stroke_scale: 1.,
            text_gamma: 0.0,
            text_contrast: 0.5,
            experimental_layer_grouping: false,
            pixel_geometry: PixelGeometry::default(),
            scrollbar: false,
            scrollbar_width: 4.0,
            scrollbar_opacity: 0.25,
            panel_shadow_line_width: 1.0,
            panel_shadow_line_opacity: 0.5,
        }
    }
}

// Since draw commmands are inserted into a heap, we need to implement Ord such that
// the commands that should be processed first (such as window draw commands or close
// window) are sorted as larger than the ones that should be handled later
// So the order of the variants here matters so that the derive implementation can get
// the order in the binary heap correct
#[derive(Debug, Clone, PartialEq)]
pub enum DrawCommand {
    UpdateCursor(Cursor),
    /// The next cursor move of the batch has no animation.
    CursorJump,
    FontChanged(String),
    LineSpaceChanged(f32),
    DefaultStyleChanged(Style),
    ModeChanged(EditorMode),
    StartupMessage {
        message: StartupMessage,
        replace_last: bool,
        append: bool,
    },
    ClearStartupMessages,
    StartupPrompt,
    ReplayStartupMessages,
    UIReady,
    #[cfg(target_os = "macos")]
    ScrollbarSnapshot(ScrollbarSnapshot),
    Window {
        grid_id: u64,
        command: WindowDrawCommand,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupMessageFlush {
    RestoreMessageUi,
    Replay,
}

pub struct Renderer {
    cursor_renderer: CursorRenderer,
    pub grid_renderer: GridRenderer,
    current_mode: EditorMode,

    pub progress_bar: ProgressBar,

    pub rendered_windows: HashMap<u64, RenderedWindow>,
    pub window_regions: Vec<WindowDrawDetails>,
    /// committed with this route grids, including before its OS window exists.
    #[cfg(target_os = "macos")]
    pub scrollbar_snapshot: Option<ScrollbarSnapshot>,

    profiler: profiler::Profiler,
    pub os_scale_factor: f64,
    pub user_scale_factor: f64,

    settings: Arc<Settings>,
    message_selection: Option<MessageSelection>,
    startup_messages: Vec<StartupMessage>,
    startup_message_ui_restored: bool,
    bottom_band: Option<BottomBand>,
}

/// The rows below the windows at the bottom of the layout, with GridVAlign::Partial. Neovim
/// has one row more than fits, so these rows move up over the last row of those windows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BottomBand {
    /// The pixel y where the band starts.
    pub split_y: f32,
    /// The number of pixels that the band moves up.
    pub shift: f32,
}

/// Results of processing the draw commands from the command channel.
pub struct DrawCommandResult {
    #[cfg(target_os = "macos")]
    pub scrollbar_changed: bool,
    #[cfg(target_os = "macos")]
    pub default_style_changed: bool,
    pub font_changed: bool,
    pub should_show: bool,
    pub startup_message_flush: Option<StartupMessageFlush>,
    pub startup_messages: Vec<StartupMessage>,
}

impl Renderer {
    pub fn new(os_scale_factor: f64, init_config: Config, settings: Arc<Settings>) -> Self {
        let window_settings = settings.get::<WindowSettings>();

        let user_scale_factor = window_settings.scale_factor.into();
        let scale_factor = user_scale_factor * os_scale_factor;
        let cursor_renderer = CursorRenderer::new(settings.clone());
        let mut grid_renderer = GridRenderer::new(scale_factor, settings.clone());
        let mut font_config_state = settings.get::<FontConfigState>();
        font_config_state.has_font = init_config.font.is_some();
        settings.set(&font_config_state);
        grid_renderer.update_font_options(init_config.font.map(|x| x.into()).unwrap_or_default());
        grid_renderer.handle_box_drawing_update(init_config.box_drawing.unwrap_or_default());
        let current_mode = EditorMode::Unknown(String::from(""));

        let rendered_windows = HashMap::new();
        let window_regions = Vec::new();

        let profiler = profiler::Profiler::new(12.0, settings.clone());

        let progress_bar = ProgressBar::new();

        Renderer {
            rendered_windows,
            #[cfg(target_os = "macos")]
            scrollbar_snapshot: None,
            cursor_renderer,
            grid_renderer,
            current_mode,
            window_regions,
            profiler,
            progress_bar,
            os_scale_factor,
            user_scale_factor,
            settings,
            message_selection: None,
            startup_messages: Vec::new(),
            startup_message_ui_restored: false,
            bottom_band: None,
        }
    }

    pub fn handle_event(&mut self, event: &WindowEvent) {
        self.cursor_renderer.handle_event(event);
    }

    pub fn font_names(&self) -> Vec<String> { self.grid_renderer.font_names() }

    pub fn set_message_selection(&mut self, selection: Option<MessageSelection>) {
        self.message_selection = selection;
    }

    pub fn prepare_frame(&mut self) -> ShouldRender { self.cursor_renderer.prepare_frame() }

    fn background_opacity(&self) -> f32 {
        let settings = self.settings.get::<WindowSettings>();
        if settings.normal_opacity < 1.0 { settings.normal_opacity } else { settings.opacity }
    }

    #[cfg(target_os = "macos")]
    pub fn default_background_alpha(&self) -> u8 {
        self.grid_renderer.get_default_background(self.background_opacity()).a()
    }

    pub fn draw_frame(&mut self, root_canvas: &Canvas, content_region: &PixelRect<f32>, dt: f32) {
        tracy_zone!("renderer_draw_frame");
        let background = self.grid_renderer.get_default_background(self.background_opacity());
        let grid_scale = self.grid_renderer.grid_scale;

        let settings = self.settings.get::<RendererSettings>();
        let layer_grouping = settings.experimental_layer_grouping;

        // only the remainder below the main grid is available for bottom
        // filling. A popup can be bottommost in its layer while another
        // layer still owns the rows below it. None disables expansion when
        // the setting is off or the main grid is not available yet.
        let bottom_fill_y = self.bottom_fill_y(settings.fill_bottom_background, grid_scale);

        root_canvas.clear(background);
        root_canvas.save();
        root_canvas.reset_matrix();
        root_canvas.clip_rect(to_skia_rect(content_region), None, Some(false));

        for window in self.rendered_windows.values_mut() {
            window.pixel_shift_y = 0.0;
        }
        let window_settings = self.settings.get::<WindowSettings>();
        let bottom_band = if window_settings.grid_valign == GridVAlign::Partial {
            find_bottom_band(&self.rendered_windows, grid_scale, content_region)
        } else {
            None
        };
        self.bottom_band = bottom_band;
        if let Some(band) = bottom_band {
            let mut float_shifts = self
                .rendered_windows
                .values()
                .filter(|window| window.anchor_info.is_some())
                .map(|window| {
                    let region = window.pixel_region(grid_scale);
                    // A float that reaches into the band moves up with it, so that it stays
                    // complete.
                    let band_shift =
                        if region.max.y > band.split_y + 0.5 { -band.shift } else { 0.0 };
                    let attached_shift =
                        attached_inner_shift(&self.rendered_windows, window, region, grid_scale);
                    FloatShift {
                        id: window.id,
                        region,
                        hidden: window.hidden,
                        band_shift,
                        attached_shift,
                    }
                })
                .collect_vec();
            stack_on_band_floats(&mut float_shifts);
            for float in float_shifts {
                if let Some(window) = self.rendered_windows.get_mut(&float.id) {
                    window.pixel_shift_y = float.band_shift.min(float.attached_shift);
                }
            }
        }

        let (root_windows, floating_layers) = {
            let (mut root_windows, mut floating_windows): (
                Vec<&mut RenderedWindow>,
                Vec<&mut RenderedWindow>,
            ) = self
                .rendered_windows
                .values_mut()
                .filter(|window| !window.hidden)
                .partition(|window| window.anchor_info.is_none());

            root_windows
                .sort_by(|window_a, window_b| window_a.id.partial_cmp(&window_b.id).unwrap());
            floating_windows.sort_by(floating_sort);

            let mut floating_layers = vec![];

            let mut base_zindex = 0;
            let mut last_zindex = 0;
            let mut current_windows = vec![];

            let mut prev_is_message = false;
            for window in floating_windows {
                let zindex = window.anchor_info.as_ref().unwrap().sort_order.z_index;
                log::debug!("zindex: {zindex}, base: {base_zindex}");
                let is_message = matches!(window.window_type, WindowType::Message { .. });
                // NOTE: The message window is always on it's own layer
                if !current_windows.is_empty() && zindex != last_zindex
                    || is_message
                    || prev_is_message
                {
                    // Group floating windows by consecutive z indices if layer_grouping is enabled,
                    // Otherwise group all windows inside a single layer

                    if !layer_grouping || zindex - last_zindex > 1 {
                        for windows in group_windows(current_windows, grid_scale) {
                            floating_layers.push(FloatingLayer { windows });
                        }
                        current_windows = vec![];
                    }
                }
                prev_is_message = is_message;

                if current_windows.is_empty() {
                    base_zindex = zindex;
                }
                current_windows.push(window);
                last_zindex = zindex;
            }

            if !current_windows.is_empty() {
                for windows in group_windows(current_windows, grid_scale) {
                    floating_layers.push(FloatingLayer { windows });
                }
            }

            for layer in &mut floating_layers {
                layer.windows.sort_by(floating_sort);
                log::debug!(
                    "layer: {:?}",
                    layer
                        .windows
                        .iter()
                        .map(|w| (w.id, w.anchor_info.as_ref().unwrap().sort_order.clone()))
                        .collect_vec()
                );
            }

            (root_windows, floating_layers)
        };

        let scrollbar = settings.scrollbar.then(|| {
            let foreground = self.grid_renderer.default_style.colors.foreground;
            let color = foreground.unwrap_or(Color4f::new(1.0, 1.0, 1.0, 1.0));
            ScrollbarStyle {
                width: settings.scrollbar_width * self.os_scale_factor as f32,
                color: Color4f { a: settings.scrollbar_opacity.clamp(0.0, 1.0), ..color },
            }
        });
        let panels = root_windows
            .iter()
            .filter_map(|window| Some((window.pixel_region(grid_scale), window.panel_shadow?)))
            .collect_vec();
        let max_root_x = max_window_max_x(&root_windows, grid_scale);
        let root_window_regions = root_windows
            .into_iter()
            .flat_map(|window| {
                let region = window.pixel_region(grid_scale);
                let rightmost_root_window = is_rightmost_window_edge(region.max.x, max_root_x);
                let draw = |window: &mut RenderedWindow, clip: Option<PixelRect<f32>>| {
                    root_canvas.save();
                    if let Some(clip) = clip {
                        root_canvas.clip_rect(to_skia_rect(&clip), None, Some(false));
                    }
                    // The toggle gates expansion before drawing. Draw also
                    // returns that region for mouse hit testing, so skipping
                    // only the paint would leave an invisible hit area.
                    let mut details = window.draw(
                        root_canvas,
                        background,
                        grid_scale,
                        Some(*content_region),
                        rightmost_root_window,
                        bottom_fill_y,
                    );
                    if let Some(style) = &scrollbar
                        && window.id != BASE_GRID_ID
                    {
                        window.draw_scrollbar(root_canvas, grid_scale, style, clip);
                    }
                    root_canvas.restore();
                    if let Some(clip) = clip {
                        details.region.min.y = details.region.min.y.max(clip.min.y);
                        details.region.max.y = details.region.max.y.min(clip.max.y);
                        details.inner_y_range.0 = details.inner_y_range.0.max(clip.min.y);
                        details.inner_y_range.1 = details.inner_y_range.1.min(clip.max.y);
                    }
                    details
                };

                let Some(band) = bottom_band else {
                    return vec![draw(window, None)];
                };
                let above = PixelRect::new(
                    content_region.min,
                    PixelPos::new(content_region.max.x, band.split_y),
                );
                if window.id == BASE_GRID_ID {
                    let below = PixelRect::new(
                        PixelPos::new(content_region.min.x, band.split_y),
                        content_region.max,
                    );
                    let upper_part = draw(window, Some(above));
                    window.pixel_shift_y = -band.shift;
                    let band_part = draw(window, Some(below));
                    window.pixel_shift_y = 0.0;
                    vec![upper_part, band_part]
                } else if is_bottom_partial_window(window, grid_scale, band) {
                    vec![draw(window, Some(above))]
                } else {
                    vec![draw(window, None)]
                }
            })
            .collect_vec();

        let line_width = match settings.panel_shadow_line_width {
            width if width > 0.0 => (width * self.os_scale_factor as f32).round().max(1.0),
            _ => 0.0,
        };
        draw_panel_shadows(
            root_canvas,
            &panels,
            &settings,
            grid_scale,
            *content_region,
            line_width,
        );

        let floating_window_regions = floating_layers
            .into_iter()
            .flat_map(|mut layer| {
                layer.draw(
                    root_canvas,
                    &settings,
                    background,
                    grid_scale,
                    Some(*content_region),
                    bottom_fill_y,
                )
            })
            .collect_vec();

        self.window_regions =
            root_window_regions.into_iter().chain(floating_window_regions).collect();
        self.draw_message_selection(root_canvas, grid_scale);
        self.cursor_renderer.draw(&mut self.grid_renderer, root_canvas);

        self.profiler.draw(root_canvas, dt);

        let grid_size = self.get_grid_size();

        root_canvas.restore();

        let progress_bar_settings = self.settings.get::<ProgressBarSettings>();
        self.progress_bar.draw(&progress_bar_settings, root_canvas, &self.grid_renderer, grid_size);

        #[cfg(feature = "profiling")]
        plot_skia_cache();
    }

    fn bottom_fill_y(&self, enabled: bool, grid_scale: GridScale) -> Option<f32> {
        let main_grid = self.rendered_windows.get(&BASE_GRID_ID)?;
        if !enabled || main_grid.hidden || main_grid.grid_size.height == 0 {
            return None;
        }

        Some(main_grid.pixel_region(grid_scale).max.y)
    }

    fn message_selection_window(&self) -> Option<(&MessageSelection, &RenderedWindow)> {
        let selection = self.message_selection.as_ref()?;
        let window = self.rendered_windows.get(&selection.grid_id)?;
        if !matches!(window.window_type, WindowType::Message { .. }) {
            return None;
        }

        Some((selection, window))
    }

    fn draw_message_selection(&mut self, root_canvas: &Canvas, grid_scale: GridScale) {
        let Some((selection, window)) = self.message_selection_window() else {
            return;
        };

        let height = window.grid_size.height;
        let width = window.grid_size.width;
        if height == 0 || width == 0 {
            return;
        }

        let max_row = height - 1;
        let max_col = width - 1;
        let start_row = selection.start.y.min(max_row);
        let end_row = selection.end.y.min(max_row);
        let (row_start, row_end) =
            if start_row <= end_row { (start_row, end_row) } else { (end_row, start_row) };

        let start_col = selection.start.x.min(max_col);
        let end_col = selection.end.x.min(max_col);
        let (col_start, col_end) =
            if start_col <= end_col { (start_col, end_col) } else { (end_col, start_col) };

        let pixel_region = window.pixel_region(grid_scale);
        root_canvas.save();
        root_canvas.clip_rect(to_skia_rect(&pixel_region), None, Some(false));

        let selection_color = self
            .grid_renderer
            .default_style
            .colors
            .foreground
            .or(self.grid_renderer.default_style.colors.background)
            .unwrap_or_else(|| Color4f::from(self.grid_renderer.get_default_background(1.0)));

        let mut paint = Paint::new(selection_color, None);
        paint.set_anti_alias(false);
        paint.set_alpha_f(MESSAGE_SELECTION_ALPHA);

        for row in row_start..=row_end {
            let row_start_col = if row == row_start { col_start } else { 0 };
            let row_end_col = if row == row_end { col_end } else { max_col };
            if let Some(rect) = window.grid_row_rect(row, row_start_col, row_end_col, grid_scale) {
                root_canvas.draw_rect(rect, &paint);
            }
        }

        root_canvas.restore();
    }

    pub fn animate_frame(
        &mut self,
        grid_rect: &GridRect<f32>,
        content_region: &PixelRect<f32>,
        dt: f32,
    ) -> bool {
        let grid_scale = self.grid_renderer.grid_scale;
        let window_settings = self.settings.get::<WindowSettings>();
        let bottom_band = if window_settings.grid_valign == GridVAlign::Partial {
            find_bottom_band(&self.rendered_windows, grid_scale, content_region)
        } else {
            None
        };
        self.bottom_band = bottom_band;

        let cursor = self.cursor_renderer.cursor();
        let cursor_window = cursor.parent_window_id;
        let cursor_row = cursor.grid_position.1 as u32;

        let windows = {
            let (mut root_windows, mut floating_windows): (
                Vec<&mut RenderedWindow>,
                Vec<&mut RenderedWindow>,
            ) = self
                .rendered_windows
                .values_mut()
                .filter(|window| !window.hidden)
                .partition(|window| window.anchor_info.is_none());

            root_windows
                .sort_by(|window_a, window_b| window_a.id.partial_cmp(&window_b.id).unwrap());

            floating_windows.sort_by(floating_sort);

            root_windows.into_iter().chain(floating_windows)
        };

        let settings = self.settings.get::<RendererSettings>();
        // Clippy recommends short-circuiting with any which is not what we want
        #[allow(clippy::unnecessary_fold)]
        let mut animating = windows.fold(false, |acc, window| {
            let window_animating = window.animate(&settings, grid_rect, dt);
            let partial_shift = bottom_band
                .filter(|&band| is_bottom_partial_window(window, grid_scale, band))
                .map(|band| band.shift);
            let window_cursor_row = (window.id == cursor_window).then_some(cursor_row);
            let partial_animating = window.update_partial_shift(
                partial_shift,
                window_cursor_row,
                settings.scroll_animation_length,
                dt,
            );
            acc | window_animating | partial_animating
        });

        let windows = &self.rendered_windows;
        self.cursor_renderer.update_cursor_destination(grid_scale, windows, self.bottom_band);

        animating |= self.cursor_renderer.animate(&self.current_mode, &self.grid_renderer, dt);

        let progress_bar_settings = self.settings.get::<ProgressBarSettings>();
        self.progress_bar.animate(&progress_bar_settings, dt);
        animating |= self.progress_bar.is_active();

        animating
    }

    pub fn handle_config_changed(&mut self, config: RendererHotReloadConfigs) {
        match config {
            RendererHotReloadConfigs::Font(font) => {
                let font = *font;
                let mut font_config_state = self.settings.get::<FontConfigState>();
                font_config_state.has_font = font.is_some();
                self.settings.set(&font_config_state);
                match font {
                    Some(font) => {
                        self.grid_renderer.update_font_options(font.into());
                    }
                    None => {
                        self.grid_renderer.update_font_options(FontOptions::default());
                    }
                }
            }
            RendererHotReloadConfigs::BoxDrawing(settings) => {
                self.grid_renderer.handle_box_drawing_update(settings.unwrap_or_default())
            }
        }
    }

    pub fn handle_draw_commands(&mut self, batch: Vec<DrawCommand>) -> DrawCommandResult {
        let settings = self.settings.get::<RendererSettings>();
        let mut result = DrawCommandResult {
            #[cfg(target_os = "macos")]
            scrollbar_changed: false,
            #[cfg(target_os = "macos")]
            default_style_changed: false,
            font_changed: false,
            should_show: false,
            startup_message_flush: None,
            startup_messages: vec![],
        };

        for draw_command in batch {
            self.handle_draw_command(draw_command, &mut result);
            tracy_named_frame!("neovim draw batch processed");
        }

        if self.should_auto_replay_startup_messages(&result) {
            result.startup_message_flush = Some(StartupMessageFlush::Replay);
        }

        if result.startup_message_flush.is_some() {
            result.startup_messages = self.take_startup_messages();
        }

        self.flush(&settings);

        result
    }

    pub fn sync_scale_factor(&mut self) {
        let user_scale_factor = self.settings.get::<WindowSettings>().scale_factor.into();
        self.handle_user_scale_factor_change(user_scale_factor);
    }

    pub fn handle_user_scale_factor_change(&mut self, user_scale_factor: f64) {
        self.user_scale_factor = user_scale_factor;
        self.update_scale_factor();
    }

    pub fn handle_os_scale_factor_change(&mut self, os_scale_factor: f64) {
        self.os_scale_factor = os_scale_factor;
        self.update_scale_factor();
    }

    fn update_scale_factor(&mut self) {
        self.grid_renderer
            .handle_scale_factor_update(self.os_scale_factor * self.user_scale_factor);
    }

    pub fn prepare_lines(&mut self, force: bool) {
        let opacity = self.settings.get::<WindowSettings>().opacity;
        self.rendered_windows
            .iter_mut()
            .for_each(|(_, w)| w.prepare_lines(&mut self.grid_renderer, opacity, force));
    }

    fn handle_draw_command(&mut self, draw_command: DrawCommand, result: &mut DrawCommandResult) {
        match draw_command {
            DrawCommand::Window { grid_id, command: WindowDrawCommand::Close } => {
                self.rendered_windows.remove(&grid_id);
            }
            DrawCommand::Window { grid_id, command } => {
                match self.rendered_windows.entry(grid_id) {
                    Entry::Occupied(mut occupied_entry) => {
                        let rendered_window = occupied_entry.get_mut();
                        rendered_window.handle_window_draw_command(command);
                    }
                    Entry::Vacant(vacant_entry) => match command {
                        WindowDrawCommand::Position { .. }
                        | WindowDrawCommand::ViewportMargins { .. } => {
                            let mut new_window = RenderedWindow::new(grid_id);
                            new_window.handle_window_draw_command(command);
                            vacant_entry.insert(new_window);
                        }
                        _ => {
                            let settings = self.settings.get::<CmdLineSettings>();
                            // Neovim can emit draw commands before a window is positioned when using multigrid.
                            if !settings.no_multi_grid {
                                log::warn!(
                                    "Ignoring {command:?} sent for uninitialized grid {grid_id}"
                                );
                            }
                        }
                    },
                }
            }
            DrawCommand::UpdateCursor(new_cursor) => {
                self.cursor_renderer.update_cursor(new_cursor);
            }
            DrawCommand::CursorJump => {
                self.cursor_renderer.skip_next_animation();
            }
            #[cfg(target_os = "macos")]
            DrawCommand::ScrollbarSnapshot(snapshot) => {
                self.scrollbar_snapshot = Some(snapshot);
                result.scrollbar_changed = true;
            }
            DrawCommand::FontChanged(new_font) => {
                self.grid_renderer.update_font(&new_font);
                result.font_changed = true;
            }
            DrawCommand::LineSpaceChanged(new_linespace) => {
                self.grid_renderer.update_linespace(new_linespace);
                result.font_changed = true;
            }
            DrawCommand::DefaultStyleChanged(new_style) => {
                self.grid_renderer.default_style = Arc::new(new_style);
                #[cfg(target_os = "macos")]
                {
                    result.default_style_changed = true;
                }
            }
            DrawCommand::ModeChanged(new_mode) => {
                self.current_mode = new_mode;
            }
            DrawCommand::StartupMessage { message, replace_last, append } => {
                self.push_startup_message(message, replace_last, append);
            }
            DrawCommand::ClearStartupMessages => {
                self.startup_messages.pop();
            }
            DrawCommand::StartupPrompt => {
                result.should_show = true;
                result.startup_message_flush = Some(StartupMessageFlush::RestoreMessageUi);
            }
            DrawCommand::ReplayStartupMessages => {
                self.startup_message_ui_restored = true;
                result.startup_message_flush = Some(StartupMessageFlush::Replay);
            }
            DrawCommand::UIReady => {
                result.should_show = true;
                result.startup_message_flush = Some(StartupMessageFlush::RestoreMessageUi);
            }
        }
    }

    fn should_auto_replay_startup_messages(&self, result: &DrawCommandResult) -> bool {
        self.startup_message_ui_restored
            && result.startup_message_flush.is_none()
            && !self.startup_messages.is_empty()
    }

    fn push_startup_message(&mut self, message: StartupMessage, replace_last: bool, append: bool) {
        match (append, replace_last, self.startup_messages.last_mut()) {
            (true, _, Some(last_message)) => last_message.content.push_str(&message.content),
            (_, true, Some(last_message)) => *last_message = message,
            _ => {
                self.startup_messages.push(message);
                self.trim_startup_messages();
            }
        }
    }

    fn trim_startup_messages(&mut self) {
        let overflow = self.startup_messages.len().saturating_sub(STARTUP_MESSAGE_LIMIT);
        if overflow > 0 {
            self.startup_messages.drain(..overflow);
        }
    }

    fn take_startup_messages(&mut self) -> Vec<StartupMessage> {
        std::mem::take(&mut self.startup_messages)
            .into_iter()
            .flat_map(|message| {
                let kind = message.kind;
                message
                    .content
                    .lines()
                    .map(str::trim_end)
                    .filter(|line| !line.is_empty())
                    .map(move |line| StartupMessage { kind, content: line.to_string() })
                    .collect_vec()
            })
            .collect()
    }

    pub fn flush(&mut self, renderer_settings: &RendererSettings) {
        self.rendered_windows.iter_mut().for_each(|(_, w)| w.flush(renderer_settings));
    }

    pub fn clear(&mut self) {
        self.rendered_windows.clear();
        #[cfg(target_os = "macos")]
        {
            self.scrollbar_snapshot = None;
        }
        self.window_regions.clear();
        self.cursor_renderer = CursorRenderer::new(self.settings.clone());
        self.progress_bar = ProgressBar::new();
        self.current_mode = EditorMode::Unknown(String::new());
        self.message_selection = None;
        self.startup_messages.clear();
        self.startup_message_ui_restored = false;
    }

    pub fn get_cursor_destination(&self) -> PixelPos<f32> { self.cursor_renderer.get_destination() }

    pub fn get_grid_size(&self) -> GridSize<u32> {
        if let Some(main_grid) = self.rendered_windows.get(&1) {
            main_grid.grid_size
        } else {
            DEFAULT_GRID_SIZE
        }
    }
}

/// Finds the band for GridVAlign::Partial: the base grid ends below the content region, and the
/// band is the part of the base grid below the lowest editor window.
fn find_bottom_band(
    windows: &HashMap<u64, RenderedWindow>,
    grid_scale: GridScale,
    content_region: &PixelRect<f32>,
) -> Option<BottomBand> {
    let base = windows.get(&BASE_GRID_ID).filter(|window| !window.hidden)?;
    let shift = base.pixel_region(grid_scale).max.y - content_region.max.y;
    if shift < 0.5 || shift >= grid_scale.height() {
        return None;
    }
    let windows_bottom = windows
        .values()
        .filter(|window| {
            !window.hidden
                && window.id != BASE_GRID_ID
                && window.anchor_info.is_none()
                && window.window_type == WindowType::Editor
        })
        .map(|window| window.pixel_region(grid_scale).max.y)
        .fold(f32::NEG_INFINITY, f32::max);
    windows_bottom.is_finite().then_some(BottomBand { split_y: windows_bottom - shift, shift })
}

fn is_bottom_partial_window(
    window: &RenderedWindow,
    grid_scale: GridScale,
    band: BottomBand,
) -> bool {
    !window.hidden
        && window.id != BASE_GRID_ID
        && window.anchor_info.is_none()
        && window.window_type == WindowType::Editor
        && (window.pixel_region(grid_scale).max.y - (band.split_y + band.shift)).abs() < 0.5
}

/// The shift of the scrollable rows under a float: the `inner_shift_y` of the root window that
/// the float is attached to, directly or through other floats. The float moves with the text, but
/// not above the scrollable rows, so that it does not cover a top margin such as the winbar.
fn attached_inner_shift(
    windows: &HashMap<u64, RenderedWindow>,
    float: &RenderedWindow,
    float_region: PixelRect<f32>,
    grid_scale: GridScale,
) -> f32 {
    let mut parent_id = match &float.anchor_info {
        Some(anchor) => anchor.anchor_grid_id,
        None => return 0.0,
    };
    // The depth limit stops a chain of anchors that forms a loop.
    for _ in 0..windows.len() {
        let Some(parent) = windows.get(&parent_id) else {
            return 0.0;
        };
        if let Some(anchor) = &parent.anchor_info {
            parent_id = anchor.anchor_grid_id;
            continue;
        }
        let shift = parent.inner_shift_y();
        if shift == 0.0 {
            return 0.0;
        }
        let inner_top = parent.inner_region(parent.pixel_region(grid_scale), grid_scale).top;
        return shift.max(inner_top - float_region.min.y).min(0.0);
    }
    0.0
}

struct FloatShift {
    id: u64,
    region: PixelRect<f32>,
    hidden: bool,
    band_shift: f32,
    attached_shift: f32,
}

/// A float that rests on top of a visible float in the bottom band moves up with the band, so
/// that the lower float does not slide under it. The command-line completion menu rests on the
/// message row this way.
fn stack_on_band_floats(floats: &mut [FloatShift]) {
    // From the bottom up, so that a whole stack of floats moves together.
    floats.sort_by(|a, b| b.region.max.y.total_cmp(&a.region.max.y));
    for i in 0..floats.len() {
        let region = floats[i].region;
        let support_shift = floats[..i]
            .iter()
            .filter(|below| {
                !below.hidden
                    && (below.region.min.y - region.max.y).abs() < 0.5
                    && below.region.min.x < region.max.x
                    && region.min.x < below.region.max.x
            })
            .map(|below| below.band_shift)
            .fold(0.0, f32::min);
        floats[i].band_shift = floats[i].band_shift.min(support_shift);
    }
}

pub fn is_rightmost_window_edge(region_max_x: f32, max_x: f32) -> bool {
    max_x.is_finite() && (region_max_x - max_x).abs() <= f32::EPSILON
}

pub fn max_window_max_x(windows: &[&mut RenderedWindow], grid_scale: GridScale) -> f32 {
    windows.iter().fold(f32::NEG_INFINITY, |max_x, window| {
        let region = window.pixel_region(grid_scale);
        max_x.max(region.max.x)
    })
}

/// Defines how floating windows are sorted.
fn floating_sort(window_a: &&mut RenderedWindow, window_b: &&mut RenderedWindow) -> Ordering {
    let orda = &window_a.anchor_info.as_ref().unwrap().sort_order;
    let ordb = &window_b.anchor_info.as_ref().unwrap().sort_order;
    orda.cmp(ordb)
}

#[derive(Clone)]
pub enum WindowConfigType {
    OpenGL(glutin::config::Config),
    #[cfg(target_os = "windows")]
    Direct3D,
    #[cfg(target_os = "macos")]
    Metal,
}

#[derive(Clone)]
pub struct WindowConfig {
    pub window: Rc<Window>,
    pub config: WindowConfigType,
}

#[cfg(target_os = "macos")]
pub fn build_window_config(
    window_attributes: WindowAttributes,
    event_loop: &ActiveEventLoop,
    settings: &Settings,
) -> WindowConfig {
    let cmd_line_settings = settings.get::<CmdLineSettings>();
    if cmd_line_settings.opengl {
        opengl::build_window(window_attributes, event_loop)
    } else {
        let window = event_loop.create_window(window_attributes).unwrap();
        let config = WindowConfigType::Metal;
        WindowConfig { window: window.into(), config }
    }
}

#[cfg(target_os = "windows")]
pub fn build_window_config(
    window_attributes: WindowAttributes,
    event_loop: &ActiveEventLoop,
    settings: &Settings,
) -> WindowConfig {
    let cmd_line_settings = settings.get::<CmdLineSettings>();
    if cmd_line_settings.opengl {
        opengl::build_window(window_attributes, event_loop)
    } else {
        let window = event_loop.create_window(window_attributes).unwrap();
        let config = WindowConfigType::Direct3D;
        WindowConfig { window: window.into(), config }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub fn build_window_config(
    window_attributes: WindowAttributes,
    event_loop: &ActiveEventLoop,
    _settings: &Settings,
) -> WindowConfig {
    opengl::build_window(window_attributes, event_loop)
}

pub trait SkiaRenderer {
    fn window(&self) -> Rc<Window>;
    fn flush(&mut self) -> Result<(), FlushError>;
    fn swap_buffers(&mut self);
    fn canvas(&mut self) -> &Canvas;
    fn resize(&mut self);
    fn create_vsync(&self, proxy: EventLoopProxy<EventPayload>) -> VSync;
    #[cfg(feature = "gpu_profiling")]
    fn tracy_create_gpu_context(&self, name: &str) -> Box<dyn GpuCtx>;
}

pub fn create_skia_renderer(
    window: &WindowConfig,
    srgb: bool,
    vsync: bool,
    settings: Arc<Settings>,
) -> Box<dyn SkiaRenderer> {
    let renderer: Box<dyn SkiaRenderer> = match &window.config {
        WindowConfigType::OpenGL(..) => {
            Box::new(opengl::OpenGLSkiaRenderer::new(window.clone(), srgb, vsync, settings.clone()))
        }
        #[cfg(target_os = "windows")]
        WindowConfigType::Direct3D => {
            Box::new(d3d::D3DSkiaRenderer::new(window.window.clone(), settings.clone()))
        }
        #[cfg(target_os = "macos")]
        WindowConfigType::Metal => Box::new(metal::MetalSkiaRenderer::new(
            window.window.clone(),
            srgb,
            vsync,
            settings.clone(),
        )),
    };
    tracy_create_gpu_context("main_render_context", renderer.as_ref());
    renderer
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::bridge::MessageKind;
    use crate::bridge::WindowAnchor;
    use crate::editor::AnchorInfo;
    use crate::editor::SortOrder;

    fn create_renderer() -> Renderer {
        let settings = Arc::new(Settings::new());
        settings.register::<WindowSettings>();
        settings.register::<RendererSettings>();
        Renderer::new(2.0, Config::default(), settings)
    }

    fn startup_message(content: &str) -> StartupMessage {
        StartupMessage { kind: MessageKind::Error, content: content.to_string() }
    }

    /// A positioned root grid with spare space below and to the right. Each
    /// test gets its own renderer and raster surface. Line pictures are
    /// left empty, so the assertions check the returned geometry without
    /// verifying background colors. Drawing again on the same fixture
    /// checks that settings are read again without recreating the window.
    struct RootWindowFixture {
        renderer: Renderer,
        surface: skia_safe::Surface,
        grid_region: PixelRect<f32>,
        content_region: PixelRect<f32>,
    }

    impl RootWindowFixture {
        fn new() -> Self {
            let mut renderer = create_renderer();
            renderer.settings.register::<cursor_renderer::CursorSettings>();
            renderer.settings.register::<ProgressBarSettings>();
            let mut window = RenderedWindow::new(BASE_GRID_ID);
            window.handle_window_draw_command(WindowDrawCommand::Position {
                grid_position: (0.0, 0.0),
                grid_size: (20, 4),
                anchor_info: None,
                window_type: WindowType::Editor,
            });

            let grid_scale = renderer.grid_renderer.grid_scale;
            let grid_region = window.pixel_region(grid_scale);
            let content_region = PixelRect::new(
                grid_region.min,
                PixelPos::new(
                    grid_region.max.x + grid_scale.width() / 2.0,
                    grid_region.max.y + grid_scale.height() / 2.0,
                ),
            );

            renderer.rendered_windows.insert(BASE_GRID_ID, window);
            let surface = skia_safe::surfaces::raster_n32_premul((
                content_region.max.x.ceil() as i32,
                content_region.max.y.ceil() as i32,
            ))
            .unwrap();

            Self { renderer, surface, grid_region, content_region }
        }

        fn draw(&mut self) -> PixelRect<f32> {
            self.renderer.draw_frame(self.surface.canvas(), &self.content_region, 0.0);
            self.renderer.window_regions[0].region
        }
    }

    #[test]
    fn root_window_expands_bottom_and_right_edges_when_bottom_fill_is_enabled() {
        let mut fixture = RootWindowFixture::new();
        let mut settings = fixture.renderer.settings.get::<RendererSettings>();
        settings.fill_bottom_background = true;
        fixture.renderer.settings.set(&settings);

        let region = fixture.draw();

        assert_eq!(region, fixture.content_region);
    }

    #[test]
    fn root_window_expands_only_right_edge_by_default() {
        let mut fixture = RootWindowFixture::new();
        assert!(!fixture.renderer.settings.get::<RendererSettings>().fill_bottom_background);

        let region = fixture.draw();

        assert_eq!(
            region,
            PixelRect::new(
                fixture.grid_region.min,
                PixelPos::new(fixture.content_region.max.x, fixture.grid_region.max.y),
            )
        );
    }

    #[test]
    fn root_window_restores_bottom_fill_when_reenabled() {
        let mut fixture = RootWindowFixture::new();
        let mut settings = fixture.renderer.settings.get::<RendererSettings>();
        settings.fill_bottom_background = true;
        fixture.renderer.settings.set(&settings);
        assert_eq!(fixture.draw(), fixture.content_region);

        settings.fill_bottom_background = false;
        fixture.renderer.settings.set(&settings);
        assert_eq!(
            fixture.draw(),
            PixelRect::new(
                fixture.grid_region.min,
                PixelPos::new(fixture.content_region.max.x, fixture.grid_region.max.y),
            )
        );

        settings.fill_bottom_background = true;
        fixture.renderer.settings.set(&settings);
        assert_eq!(fixture.draw(), fixture.content_region);
    }

    #[test]
    fn root_window_does_not_fill_bottom_without_main_grid() {
        let mut fixture = RootWindowFixture::new();
        let mut settings = fixture.renderer.settings.get::<RendererSettings>();
        settings.fill_bottom_background = true;
        fixture.renderer.settings.set(&settings);
        let mut window = fixture.renderer.rendered_windows.remove(&BASE_GRID_ID).unwrap();
        window.id = 2;
        fixture.renderer.rendered_windows.insert(window.id, window);

        let region = fixture.draw();

        assert_eq!(
            region,
            PixelRect::new(
                fixture.grid_region.min,
                PixelPos::new(fixture.content_region.max.x, fixture.grid_region.max.y),
            )
        );
    }

    #[test]
    fn user_scale_updates_apply_immediately() {
        let mut renderer = create_renderer();
        let initial_size = renderer.grid_renderer.shaper.current_size();

        renderer.handle_user_scale_factor_change(1.5);

        assert_eq!(renderer.user_scale_factor, 1.5);
        assert_eq!(renderer.grid_renderer.shaper.current_size(), initial_size * 1.5);
    }

    #[test]
    fn scale_can_be_resynced_from_settings_after_renderer_creation() {
        let settings = Arc::new(Settings::new());
        settings.register::<WindowSettings>();

        let mut renderer = Renderer::new(1.0, Config::default(), settings.clone());
        let initial_size = renderer.grid_renderer.shaper.current_size();

        let mut window_settings = settings.get::<WindowSettings>();
        window_settings.scale_factor = 1.5;
        settings.set(&window_settings);

        renderer.sync_scale_factor();

        assert_eq!(renderer.user_scale_factor, 1.5);
        assert_eq!(renderer.grid_renderer.shaper.current_size(), initial_size * 1.5);
    }

    #[test]
    fn startup_messages_are_kept_until_ui_ready() {
        let mut renderer = create_renderer();

        let result = renderer.handle_draw_commands(vec![DrawCommand::StartupMessage {
            message: startup_message("boom"),
            replace_last: false,
            append: false,
        }]);

        assert!(!result.should_show);
        assert_eq!(result.startup_message_flush, None);
        assert!(result.startup_messages.is_empty());

        let result = renderer.handle_draw_commands(vec![DrawCommand::UIReady]);

        assert!(result.should_show);
        assert_eq!(result.startup_message_flush, Some(StartupMessageFlush::RestoreMessageUi));
        assert_eq!(result.startup_messages, vec![startup_message("boom")]);
    }

    #[test]
    fn startup_messages_after_ui_ready_in_same_batch_are_included() {
        let mut renderer = create_renderer();

        let result = renderer.handle_draw_commands(vec![
            DrawCommand::UIReady,
            DrawCommand::StartupMessage {
                message: startup_message("boom"),
                replace_last: false,
                append: false,
            },
        ]);

        assert!(result.should_show);
        assert_eq!(result.startup_message_flush, Some(StartupMessageFlush::RestoreMessageUi));
        assert_eq!(result.startup_messages, vec![startup_message("boom")]);
    }

    #[test]
    fn startup_prompt_flushes_startup_messages() {
        let mut renderer = create_renderer();

        let result = renderer.handle_draw_commands(vec![
            DrawCommand::StartupMessage {
                message: startup_message("boom"),
                replace_last: false,
                append: false,
            },
            DrawCommand::StartupPrompt,
        ]);

        assert!(result.should_show);
        assert_eq!(result.startup_message_flush, Some(StartupMessageFlush::RestoreMessageUi));
        assert_eq!(result.startup_messages, vec![startup_message("boom")]);
    }

    #[test]
    fn startup_message_clear_drops_only_latest_message() {
        let mut renderer = create_renderer();

        let result = renderer.handle_draw_commands(vec![
            DrawCommand::StartupMessage {
                message: startup_message("boom"),
                replace_last: false,
                append: false,
            },
            DrawCommand::StartupMessage {
                message: startup_message("progress"),
                replace_last: false,
                append: false,
            },
            DrawCommand::ClearStartupMessages,
            DrawCommand::UIReady,
        ]);

        assert!(result.should_show);
        assert_eq!(result.startup_message_flush, Some(StartupMessageFlush::RestoreMessageUi));
        assert_eq!(result.startup_messages, vec![startup_message("boom")]);
    }

    #[test]
    fn startup_messages_can_replay_after_message_ui_restore() {
        let mut renderer = create_renderer();

        let result = renderer.handle_draw_commands(vec![
            DrawCommand::StartupMessage {
                message: startup_message("boom"),
                replace_last: false,
                append: false,
            },
            DrawCommand::ReplayStartupMessages,
        ]);

        assert!(!result.should_show);
        assert_eq!(result.startup_message_flush, Some(StartupMessageFlush::Replay));
        assert_eq!(result.startup_messages, vec![startup_message("boom")]);
    }

    #[test]
    fn startup_messages_auto_replay_after_message_ui_restore() {
        let mut renderer = create_renderer();

        renderer.handle_draw_commands(vec![DrawCommand::ReplayStartupMessages]);
        let result = renderer.handle_draw_commands(vec![DrawCommand::StartupMessage {
            message: startup_message("boom"),
            replace_last: false,
            append: false,
        }]);

        assert!(!result.should_show);
        assert_eq!(result.startup_message_flush, Some(StartupMessageFlush::Replay));
        assert_eq!(result.startup_messages, vec![startup_message("boom")]);
    }

    #[test]
    fn startup_message_replay_state_is_reset_on_clear() {
        let mut renderer = create_renderer();

        renderer.handle_draw_commands(vec![DrawCommand::ReplayStartupMessages]);
        renderer.clear();
        let result = renderer.handle_draw_commands(vec![DrawCommand::StartupMessage {
            message: startup_message("boom"),
            replace_last: false,
            append: false,
        }]);

        assert!(!result.should_show);
        assert_eq!(result.startup_message_flush, None);
        assert!(result.startup_messages.is_empty());
    }

    #[test]
    fn startup_messages_can_replace_last_message() {
        let mut renderer = create_renderer();

        let result = renderer.handle_draw_commands(vec![
            DrawCommand::StartupMessage {
                message: startup_message("old"),
                replace_last: false,
                append: false,
            },
            DrawCommand::StartupMessage {
                message: startup_message("new"),
                replace_last: true,
                append: false,
            },
            DrawCommand::UIReady,
        ]);

        assert!(result.should_show);
        assert_eq!(result.startup_message_flush, Some(StartupMessageFlush::RestoreMessageUi));
        assert_eq!(result.startup_messages, vec![startup_message("new")]);
    }

    #[test]
    fn startup_messages_can_append_to_previous_message() {
        let mut renderer = create_renderer();

        let result = renderer.handle_draw_commands(vec![
            DrawCommand::StartupMessage {
                message: startup_message("hello"),
                replace_last: false,
                append: false,
            },
            DrawCommand::StartupMessage {
                message: startup_message(" world"),
                replace_last: false,
                append: true,
            },
            DrawCommand::UIReady,
        ]);

        assert!(result.should_show);
        assert_eq!(result.startup_message_flush, Some(StartupMessageFlush::RestoreMessageUi));
        assert_eq!(result.startup_messages, vec![startup_message("hello world")]);
    }

    #[test]
    fn startup_messages_keep_only_recent_entries() {
        let mut renderer = create_renderer();
        let mut commands = (0..(STARTUP_MESSAGE_LIMIT + 2))
            .map(|i| DrawCommand::StartupMessage {
                message: startup_message(&format!("message {i}")),
                replace_last: false,
                append: false,
            })
            .collect_vec();
        commands.push(DrawCommand::UIReady);

        let result = renderer.handle_draw_commands(commands);

        assert!(result.should_show);
        assert_eq!(result.startup_message_flush, Some(StartupMessageFlush::RestoreMessageUi));
        assert_eq!(
            result.startup_messages,
            vec![
                startup_message("message 2"),
                startup_message("message 3"),
                startup_message("message 4"),
                startup_message("message 5")
            ]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn default_background_alpha_follows_opacity_and_blend() {
        let mut renderer = create_renderer();
        assert_eq!(renderer.default_background_alpha(), 255);

        let mut settings = renderer.settings.get::<WindowSettings>();
        settings.opacity = 0.6;
        renderer.settings.set(&settings);
        assert!(renderer.default_background_alpha() < 255);

        settings.opacity = 1.0;
        settings.normal_opacity = 0.8;
        renderer.settings.set(&settings);
        assert!(renderer.default_background_alpha() < 255);

        settings.normal_opacity = 1.0;
        renderer.settings.set(&settings);
        let mut style = (*renderer.grid_renderer.default_style).clone();
        style.blend = 20;
        renderer.grid_renderer.default_style = Arc::new(style);
        assert!(renderer.default_background_alpha() < 255);
    }

    #[test]
    fn partial_valign_shifts_bottom_window_and_cursor_when_cursor_hits_last_row() {
        let mut renderer = create_renderer();
        renderer.settings.register::<cursor_renderer::CursorSettings>();
        renderer.settings.register::<ProgressBarSettings>();

        let mut window_settings = renderer.settings.get::<WindowSettings>();
        window_settings.grid_valign = GridVAlign::Partial;
        renderer.settings.set(&window_settings);

        let mut renderer_settings = renderer.settings.get::<RendererSettings>();
        renderer_settings.scroll_animation_length = 0.0;
        renderer.settings.set(&renderer_settings);

        let mut base = RenderedWindow::new(BASE_GRID_ID);
        base.handle_window_draw_command(WindowDrawCommand::Position {
            grid_position: (0.0, 0.0),
            grid_size: (20, 5),
            anchor_info: None,
            window_type: WindowType::Editor,
        });
        let mut editor = RenderedWindow::new(2);
        editor.handle_window_draw_command(WindowDrawCommand::Position {
            grid_position: (0.0, 0.0),
            grid_size: (20, 5),
            anchor_info: None,
            window_type: WindowType::Editor,
        });
        editor.handle_window_draw_command(WindowDrawCommand::ViewportMargins {
            top: 1,
            bottom: 0,
            left: 0,
            right: 0,
        });
        renderer.rendered_windows.insert(BASE_GRID_ID, base);
        renderer.rendered_windows.insert(2, editor);

        let grid_scale = renderer.grid_renderer.grid_scale;
        let line_height = grid_scale.height();
        let shift = (line_height / 4.0).round().max(2.0);
        let content_height = 5.0 * line_height - shift;
        let content_width = 20.0 * grid_scale.width();
        let content_region =
            PixelRect::new(PixelPos::ZERO, PixelPos::new(content_width, content_height));
        let grid_rect = GridRect::new(GridPos::ZERO, GridPos::new(20.0, 5.0));
        let mut surface = skia_safe::surfaces::raster_n32_premul((
            content_width.ceil() as i32,
            content_height.ceil() as i32,
        ))
        .unwrap();

        let mut cursor = Cursor::new();
        cursor.parent_window_id = 2;
        cursor.grid_position = (0, 4);
        renderer.cursor_renderer.update_cursor(cursor.clone());
        renderer.animate_frame(&grid_rect, &content_region, 0.016);
        renderer.draw_frame(surface.canvas(), &content_region, 0.016);

        assert!((renderer.get_cursor_destination().y - (4.0 * line_height - shift)).abs() < 0.01);
        let editor_details = renderer.window_regions.iter().find(|d| d.id == 2).unwrap();
        assert!((editor_details.shift_y_at(line_height * 0.5)).abs() < 0.01);
        assert!((editor_details.shift_y_at(content_height - 1.0) + shift).abs() < 0.01);

        cursor.grid_position = (0, 1);
        renderer.cursor_renderer.update_cursor(cursor);
        renderer.animate_frame(&grid_rect, &content_region, 0.016);
        renderer.draw_frame(surface.canvas(), &content_region, 0.016);

        assert!((renderer.get_cursor_destination().y - line_height).abs() < 0.01);
        let editor_details = renderer.window_regions.iter().find(|d| d.id == 2).unwrap();
        assert!((editor_details.shift_y_at(content_height - 1.0)).abs() < 0.01);
    }

    #[test]
    fn partial_valign_moves_floats_with_the_shifted_rows_of_their_window() {
        let mut renderer = create_renderer();
        renderer.settings.register::<cursor_renderer::CursorSettings>();
        renderer.settings.register::<ProgressBarSettings>();

        let mut window_settings = renderer.settings.get::<WindowSettings>();
        window_settings.grid_valign = GridVAlign::Partial;
        renderer.settings.set(&window_settings);

        let mut renderer_settings = renderer.settings.get::<RendererSettings>();
        renderer_settings.scroll_animation_length = 0.0;
        renderer.settings.set(&renderer_settings);

        let root = |id: u64| {
            let mut window = RenderedWindow::new(id);
            window.handle_window_draw_command(WindowDrawCommand::Position {
                grid_position: (0.0, 0.0),
                grid_size: (20, 8),
                anchor_info: None,
                window_type: WindowType::Editor,
            });
            window
        };
        let float = |id: u64, anchor_grid_id: u64, row: f64, height: u64| {
            let mut window = RenderedWindow::new(id);
            window.handle_window_draw_command(WindowDrawCommand::Position {
                grid_position: (0.0, row),
                grid_size: (10, height),
                anchor_info: Some(AnchorInfo {
                    anchor_grid_id,
                    anchor_type: WindowAnchor::Absolute,
                    anchor_left: 0.0,
                    anchor_top: row,
                    sort_order: SortOrder::default(),
                }),
                window_type: WindowType::Editor,
            });
            window
        };
        let mut editor = root(2);
        editor.handle_window_draw_command(WindowDrawCommand::ViewportMargins {
            top: 1,
            bottom: 0,
            left: 0,
            right: 0,
        });
        renderer.rendered_windows.insert(BASE_GRID_ID, root(BASE_GRID_ID));
        renderer.rendered_windows.insert(2, editor);
        // A float above the cursor, a float on the top scrollable row, a float attached to the
        // first float, and a float of the base grid.
        renderer.rendered_windows.insert(3, float(3, 2, 3.0, 2));
        renderer.rendered_windows.insert(4, float(4, 2, 1.0, 1));
        renderer.rendered_windows.insert(5, float(5, 3, 5.0, 1));
        renderer.rendered_windows.insert(6, float(6, BASE_GRID_ID, 2.0, 1));

        let grid_scale = renderer.grid_renderer.grid_scale;
        let line_height = grid_scale.height();
        let shift = (line_height / 4.0).round().max(2.0);
        let content_height = 8.0 * line_height - shift;
        let content_width = 20.0 * grid_scale.width();
        let content_region =
            PixelRect::new(PixelPos::ZERO, PixelPos::new(content_width, content_height));
        let grid_rect = GridRect::new(GridPos::ZERO, GridPos::new(20.0, 8.0));
        let mut surface = skia_safe::surfaces::raster_n32_premul((
            content_width.ceil() as i32,
            content_height.ceil() as i32,
        ))
        .unwrap();

        let mut frame = |renderer: &mut Renderer, cursor_row: u64| {
            let mut cursor = Cursor::new();
            cursor.parent_window_id = 2;
            cursor.grid_position = (0, cursor_row);
            renderer.cursor_renderer.update_cursor(cursor);
            renderer.animate_frame(&grid_rect, &content_region, 0.016);
            renderer.draw_frame(surface.canvas(), &content_region, 0.016);
        };
        let top_of = |renderer: &Renderer, id: u64| {
            renderer.window_regions.iter().find(|details| details.id == id).unwrap().grid_top
        };

        frame(&mut renderer, 7);
        assert!((top_of(&renderer, 3) - (3.0 * line_height - shift)).abs() < 0.01);
        assert!((top_of(&renderer, 4) - line_height).abs() < 0.01);
        assert!((top_of(&renderer, 5) - (5.0 * line_height - shift)).abs() < 0.01);
        assert!((top_of(&renderer, 6) - 2.0 * line_height).abs() < 0.01);

        frame(&mut renderer, 1);
        assert!((top_of(&renderer, 3) - 3.0 * line_height).abs() < 0.01);
        assert!((top_of(&renderer, 5) - 5.0 * line_height).abs() < 0.01);
    }

    #[test]
    fn partial_valign_moves_floats_that_rest_on_the_message_row() {
        let mut renderer = create_renderer();
        renderer.settings.register::<cursor_renderer::CursorSettings>();
        renderer.settings.register::<ProgressBarSettings>();

        let mut window_settings = renderer.settings.get::<WindowSettings>();
        window_settings.grid_valign = GridVAlign::Partial;
        renderer.settings.set(&window_settings);

        let mut renderer_settings = renderer.settings.get::<RendererSettings>();
        renderer_settings.scroll_animation_length = 0.0;
        renderer.settings.set(&renderer_settings);

        let root = |id: u64| {
            let mut window = RenderedWindow::new(id);
            window.handle_window_draw_command(WindowDrawCommand::Position {
                grid_position: (0.0, 0.0),
                grid_size: (20, 8),
                anchor_info: None,
                window_type: WindowType::Editor,
            });
            window
        };
        let float = |id: u64, row: f64, size: (u64, u64), window_type: WindowType| {
            let mut window = RenderedWindow::new(id);
            window.handle_window_draw_command(WindowDrawCommand::Position {
                grid_position: (0.0, row),
                grid_size: size,
                anchor_info: Some(AnchorInfo {
                    anchor_grid_id: BASE_GRID_ID,
                    anchor_type: WindowAnchor::NorthWest,
                    anchor_left: 0.0,
                    anchor_top: row,
                    sort_order: SortOrder::default(),
                }),
                window_type,
            });
            window
        };
        // 'cmdheight' is 0: the editor fills the grid, and the message row covers its last row.
        // Neovim gives the message grid the full height of the default grid.
        renderer.rendered_windows.insert(BASE_GRID_ID, root(BASE_GRID_ID));
        renderer.rendered_windows.insert(2, root(2));
        let message = WindowType::Message { scrolled: false };
        renderer.rendered_windows.insert(3, float(3, 7.0, (20, 8), message));
        // A completion menu on the message row, a float on that menu, and a float with a gap
        // below it.
        renderer.rendered_windows.insert(4, float(4, 4.0, (10, 3), WindowType::Editor));
        renderer.rendered_windows.insert(5, float(5, 2.0, (10, 2), WindowType::Editor));
        renderer.rendered_windows.insert(6, float(6, 0.0, (10, 1), WindowType::Editor));

        let grid_scale = renderer.grid_renderer.grid_scale;
        let line_height = grid_scale.height();
        let shift = (line_height / 4.0).round().max(2.0);
        let content_height = 8.0 * line_height - shift;
        let content_width = 20.0 * grid_scale.width();
        let content_region =
            PixelRect::new(PixelPos::ZERO, PixelPos::new(content_width, content_height));
        let grid_rect = GridRect::new(GridPos::ZERO, GridPos::new(20.0, 8.0));
        let mut surface = skia_safe::surfaces::raster_n32_premul((
            content_width.ceil() as i32,
            content_height.ceil() as i32,
        ))
        .unwrap();

        let mut frame = |renderer: &mut Renderer| {
            renderer.animate_frame(&grid_rect, &content_region, 0.016);
            renderer.draw_frame(surface.canvas(), &content_region, 0.016);
        };
        let top_of = |renderer: &Renderer, id: u64| {
            renderer.window_regions.iter().find(|details| details.id == id).unwrap().grid_top
        };

        frame(&mut renderer);
        assert!((top_of(&renderer, 3) - (7.0 * line_height - shift)).abs() < 0.01);
        assert!((top_of(&renderer, 4) - (4.0 * line_height - shift)).abs() < 0.01);
        assert!((top_of(&renderer, 5) - (2.0 * line_height - shift)).abs() < 0.01);
        assert!(top_of(&renderer, 6).abs() < 0.01);

        // A hidden message row does not move the menu.
        renderer.rendered_windows.get_mut(&3).unwrap().hidden = true;
        frame(&mut renderer);
        assert!((top_of(&renderer, 4) - 4.0 * line_height).abs() < 0.01);
    }
}
