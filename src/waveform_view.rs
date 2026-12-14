// SPDX-FileCopyrightText: 2022  Emmanuele Bassi
// SPDX-License-Identifier: GPL-3.0-or-later

// Based on gnome-sound-recorder/src/waveform.js:
// - Copyright 2013 Meg Ford
// - Copyright 2022 Kavan Mevada
// Released under the terms of the LGPL 2.0 or later

#![allow(deprecated)]

use std::{
    cell::{Cell, RefCell},
    ops::DivAssign,
};

use adw::subclass::prelude::*;
use glib::clone;
use gtk::{gdk, glib, graphene, prelude::*};
use log::{debug, warn};

use crate::audio::WaveformPeaks;

const BAR_SIZE: i32 = 2;
const SPACE_SIZE: i32 = 2;
const BLOCK_SIZE: i32 = BAR_SIZE + SPACE_SIZE;

#[derive(Debug, PartialEq)]
pub struct PeakPair {
    pub left: f64,
    pub right: f64,
}

impl PeakPair {
    pub fn new(left: f64, right: f64) -> Self {
        Self { left, right }
    }
}

impl DivAssign<f64> for PeakPair {
    fn div_assign(&mut self, rhs: f64) {
        self.left /= rhs;
        self.right /= rhs;
    }
}

#[derive(Debug)]
struct WaveformBars {
    samples: WaveformPeaks,
    max_left: f64,
    max_right: f64,
    bars: RefCell<(i32, Vec<PeakPair>)>,
}

impl WaveformBars {
    fn new(samples: WaveformPeaks) -> Self {
        let (max_right, max_left) = samples.iter().fold(
            (f64::NEG_INFINITY, f64::NEG_INFINITY),
            |(right, left), &(a, b)| (right.max(a), left.max(b)),
        );
        Self {
            samples,
            max_left,
            max_right,
            bars: RefCell::default(),
        }
    }

    fn bars(&self, width: i32) -> std::cell::Ref<'_, [PeakPair]> {
        if self.bars.borrow().0 != width {
            let mut cache = self.bars.borrow_mut();
            cache.0 = width;
            let bars = &mut cache.1;
            bars.clear();
            let n_peaks = self.samples.len();
            let pixels_per_sample = if width as usize > n_peaks.saturating_mul(BLOCK_SIZE as usize)
            {
                BLOCK_SIZE as f64
            } else {
                (width as f64 / 2.0) / n_peaks as f64
            };

            let mut current_pixel = 0.0;
            let mut count = 0;
            let mut accum = PeakPair::new(0.0, 0.0);
            // Preserve the channel scaling and grouping of the original waveform.
            for (i, &(left, right)) in self.samples.iter().enumerate() {
                current_pixel += pixels_per_sample;
                count += 1;
                accum.left += left / self.max_left;
                accum.right += right / self.max_right;
                if current_pixel > BAR_SIZE as f64 || i + 1 == n_peaks {
                    accum /= count as f64;
                    bars.push(accum);
                    accum = PeakPair::new(0.0, 0.0);
                    count = 0;
                    current_pixel -= BAR_SIZE as f64;
                }
            }
        }
        std::cell::Ref::map(self.bars.borrow(), |cache| cache.1.as_slice())
    }
}

mod imp {
    use glib::{subclass::Signal, ParamSpec, ParamSpecDouble, Value};
    use once_cell::sync::Lazy;

    use super::*;

    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub enum AnimationPhase {
        #[default]
        Idle,
        Shrink,
        Grow,
    }

    #[derive(Debug, Default)]
    pub struct WaveformView {
        pub position: Cell<f64>,
        pub hover_position: Cell<Option<f64>>,
        pub(super) peaks: RefCell<Option<WaveformBars>>,
        pub(super) next_peaks: RefCell<Option<WaveformBars>>,
        pub tick_id: RefCell<Option<gtk::TickCallbackId>>,
        pub first_frame_time: Cell<Option<i64>>,
        pub factor: Cell<Option<f64>>,
        pub phase: Cell<AnimationPhase>,
        pub animation_from: Cell<f64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for WaveformView {
        const NAME: &'static str = "AmberolWaveformView";
        type Type = super::WaveformView;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_css_name("waveformview");
            klass.set_accessible_role(gtk::AccessibleRole::Slider);
        }
    }

    impl ObjectImpl for WaveformView {
        fn properties() -> &'static [ParamSpec] {
            static PROPERTIES: Lazy<Vec<ParamSpec>> = Lazy::new(|| {
                vec![ParamSpecDouble::builder("position")
                    .minimum(0.0)
                    .maximum(1.0)
                    .default_value(0.0)
                    .build()]
            });

            PROPERTIES.as_ref()
        }

        fn set_property(&self, _id: usize, value: &Value, pspec: &ParamSpec) {
            match pspec.name() {
                "position" => self.position.replace(value.get::<f64>().unwrap()),
                _ => unimplemented!(),
            };
        }

        fn property(&self, _id: usize, pspec: &ParamSpec) -> Value {
            match pspec.name() {
                "position" => self.position.get().to_value(),
                _ => unimplemented!(),
            }
        }

        fn signals() -> &'static [Signal] {
            static SIGNALS: Lazy<Vec<Signal>> = Lazy::new(|| {
                vec![Signal::builder("position-changed")
                    .param_types([f64::static_type()])
                    .build()]
            });

            SIGNALS.as_ref()
        }

        fn constructed(&self) {
            self.parent_constructed();

            self.obj().set_focusable(true);

            self.obj().setup_gesture();

            self.obj()
                .upcast_ref::<gtk::Accessible>()
                .update_property(&[
                    (gtk::accessible::Property::ValueMin(0.0)),
                    (gtk::accessible::Property::ValueMax(1.0)),
                    (gtk::accessible::Property::ValueNow(0.0)),
                ]);
        }

        fn dispose(&self) {
            if let Some(tick_id) = self.tick_id.replace(None) {
                tick_id.remove();
            }
        }
    }

    impl WidgetImpl for WaveformView {
        fn focus(&self, direction: gtk::DirectionType) -> bool {
            debug!("WaveformView::focus({:?})", direction);
            let widget = self.obj();
            if !widget.is_focus() {
                widget.grab_focus();
                return true;
            }

            let pos = self.position.get();

            match direction {
                gtk::DirectionType::Left if pos == 0.0 => false,
                gtk::DirectionType::Left if pos > 0.0 => true,
                gtk::DirectionType::Right if pos < 1.0 => true,
                gtk::DirectionType::Right if pos == 1.0 => false,
                _ => false,
            }
        }

        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::ConstantSize
        }

        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            match orientation {
                gtk::Orientation::Horizontal => {
                    // We ask for as many samples we can fit within a 256 pixels wide area
                    if let Some(ref peaks) = *self.peaks.borrow() {
                        let width = peaks
                            .samples
                            .len()
                            .saturating_mul(BLOCK_SIZE as usize)
                            .min(256);
                        let width = width as i32;

                        (width, width, -1, -1)
                    } else {
                        (256, 256, -1, -1)
                    }
                }
                gtk::Orientation::Vertical => (48, 48, -1, -1),
                _ => (0, 0, -1, -1),
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let widget = self.obj();
            let w = widget.width();
            let h = widget.height();
            if w == 0 || h == 0 {
                return;
            }

            // Our reference line
            let center_y = h as f32 / 2.0;

            // Grab the colors
            let hc = adw::StyleManager::default().is_high_contrast();

            let style_context = widget.style_context();
            let color = style_context.color();
            let empty_opacity = if hc { 0.4 } else { 0.2 };
            let hover_opacity = if hc { 0.7 } else { 0.45 };

            let empty_color = gdk::RGBA::new(
                color.red(),
                color.green(),
                color.blue(),
                color.alpha() * empty_opacity,
            );

            let is_rtl = widget.direction() == gtk::TextDirection::Rtl;
            if let Some(ref peaks) = *self.peaks.borrow() {
                let waveform_width = w as f64;

                // We have two cursors:
                //
                // 1. the state position, updated by the player
                // 2. the hover position, updated by the motion controller
                //
                // The hover position may be behind the state position, if we are
                // scrubbing backwards; or after the state position, if we are
                // scrubbing forward.
                //
                // The area between the state position and the hover position is
                // meant to be shown as a dimmed cursor color; the area between
                // the start of the waveform and the state position is meant to be
                // shown as a full cursor color; and the area between the hover
                // position and the end of the waveform is meant to be shown as a
                // current foreground color.
                let position = if is_rtl {
                    1.0 - self.position.get()
                } else {
                    self.position.get()
                };
                let mut cursor_pos: [f64; 2] =
                    [position * waveform_width, position * waveform_width];
                if let Some(hover) = self.hover_position.get() {
                    if is_rtl {
                        if hover <= position {
                            cursor_pos[1] = hover * waveform_width;
                        } else {
                            cursor_pos[0] = hover * waveform_width;
                        }
                    } else if hover <= position {
                        cursor_pos[0] = hover * waveform_width;
                    } else {
                        cursor_pos[1] = hover * waveform_width;
                    }
                }

                let hover_color = gdk::RGBA::new(
                    color.red(),
                    color.green(),
                    color.blue(),
                    color.alpha() * hover_opacity,
                );
                let factor = self.factor.get().unwrap_or(1.0).clamp(0.0, 1.0);
                let mut offset = if is_rtl { waveform_width } else { 0.0 };

                for bar in peaks.bars(w).iter() {
                    let left = (bar.left / 2.0) * factor;
                    let right = (bar.right / 2.0) * factor;
                    let x = if is_rtl {
                        offset as f32 - BAR_SIZE as f32
                    } else {
                        offset as f32
                    };
                    let y = (center_y - right as f32 * h as f32).clamp(0.0, h as f32 / 2.0);
                    let height =
                        (right as f32 * h as f32 + left as f32 * h as f32).clamp(2.0, h as f32);
                    let block = graphene::Rect::new(x, y, BAR_SIZE as f32, height);
                    let before_cursor = |cursor| {
                        if is_rtl {
                            offset > cursor
                        } else {
                            offset < cursor
                        }
                    };
                    let bar_color = if before_cursor(cursor_pos[0]) {
                        &color
                    } else if before_cursor(cursor_pos[1]) {
                        &hover_color
                    } else {
                        &empty_color
                    };
                    snapshot.append_color(bar_color, &block);
                    offset += if is_rtl { -BLOCK_SIZE } else { BLOCK_SIZE } as f64;
                }
            } else {
                let mut offset = SPACE_SIZE;
                while offset < w - SPACE_SIZE {
                    let x = offset as f32;
                    let y = center_y - 1.0;
                    let width = BAR_SIZE as f32;
                    let height: f32 = 2.0;
                    snapshot.append_color(&color, &graphene::Rect::new(x, y, width, height));

                    offset += BLOCK_SIZE;
                }
            }
        }
    }
}

glib::wrapper! {
    pub struct WaveformView(ObjectSubclass<imp::WaveformView>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

fn ease_out_cubic(t: f64) -> f64 {
    let p = t - 1.0;
    p * p * p + 1.0
}

impl Default for WaveformView {
    fn default() -> Self {
        glib::Object::new()
    }
}

const ANIMATION_USECS: f64 = 250_000.0;

impl WaveformView {
    pub fn new() -> Self {
        Self::default()
    }

    fn setup_gesture(&self) {
        let drag_gesture = gtk::GestureDrag::new();
        drag_gesture.set_name(Some("waveform-drag"));
        drag_gesture.set_button(0);
        drag_gesture.connect_drag_begin(clone!(
            #[strong(rename_to = this)]
            self,
            move |gesture, start_x, _| {
                if !this.has_focus() {
                    this.grab_focus();
                }
                gesture.set_state(gtk::EventSequenceState::Claimed);
                this.seek_to_coord(start_x);
            }
        ));
        drag_gesture.connect_drag_update(clone!(
            #[strong(rename_to = this)]
            self,
            move |gesture, offset_x, _| {
                if !this.has_focus() {
                    this.grab_focus();
                }
                gesture.set_state(gtk::EventSequenceState::Claimed);
                this.seek_to_coord(gesture.start_point().unwrap().0 + offset_x);
            }
        ));
        self.add_controller(drag_gesture);

        let motion_gesture = gtk::EventControllerMotion::new();
        motion_gesture.set_name(Some("waveform-motion"));
        motion_gesture.connect_motion(clone!(
            #[strong(rename_to = this)]
            self,
            move |_, x, _| {
                let width = this.width() as f64;
                let position = x / width;
                this.imp().hover_position.replace(Some(position));
                this.queue_draw();
            }
        ));
        motion_gesture.connect_leave(clone!(
            #[strong(rename_to = this)]
            self,
            move |_| {
                this.imp().hover_position.replace(None);
                this.queue_draw();
            }
        ));
        self.add_controller(motion_gesture);

        let key_controller = gtk::EventControllerKey::new();
        key_controller.set_name(Some("waveform-key"));
        key_controller.connect_key_released(clone!(
            #[strong(rename_to = this)]
            self,
            move |_, keyval, _, _| {
                let delta = match keyval {
                    gdk::Key::Left => -0.05,
                    gdk::Key::Right => 0.05,
                    _ => return,
                };

                let position = this.imp().position.get() + delta;
                this.emit_by_name::<()>("position-changed", &[&position]);
            }
        ));
        self.add_controller(key_controller);
    }

    fn seek_to_coord(&self, pos: f64) {
        let width = self.width();
        let position = match self.direction() {
            gtk::TextDirection::Rtl => 1.0 - (pos / width as f64),
            _ => pos / width as f64,
        };
        debug!(
            "Seeking to coord {} (width: {}, position: {})",
            pos, width, position
        );
        self.emit_by_name::<()>("position-changed", &[&position]);
    }

    pub fn set_peaks(&self, peaks: Option<WaveformPeaks>) {
        let imp = self.imp();

        if let Some(tick_id) = imp.tick_id.replace(None) {
            tick_id.remove();
        }

        let peak_pairs = peaks.map(WaveformBars::new);
        let enable_animations = self.settings().is_gtk_enable_animations();
        if !enable_animations {
            imp.peaks.replace(peak_pairs);
            imp.next_peaks.replace(None);
            imp.factor.replace(None);
            imp.phase.replace(imp::AnimationPhase::Idle);
            self.queue_resize();
            return;
        }

        let has_current_peaks = imp.peaks.borrow().is_some();

        if peak_pairs.is_none() && !has_current_peaks {
            imp.peaks.replace(None);
            imp.next_peaks.replace(None);
            imp.factor.replace(None);
            imp.phase.replace(imp::AnimationPhase::Idle);
            self.queue_resize();
            return;
        }

        // Remember the height the waveform currently has, so a new update
        // arriving in the middle of a transition does not make it jump.
        let animation_from = if has_current_peaks {
            imp.factor.get().unwrap_or(1.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        imp.animation_from.set(animation_from);

        if has_current_peaks {
            // Shrink the old waveform first; the new one is swapped in at
            // zero height, so it never flashes at full size before growing.
            imp.next_peaks.replace(peak_pairs);
            imp.factor.replace(Some(animation_from));
            imp.phase.replace(imp::AnimationPhase::Shrink);
        } else {
            // Nothing to shrink: show the new waveform immediately and grow
            // it from the centre line.
            imp.peaks.replace(peak_pairs);
            imp.next_peaks.replace(None);
            imp.factor.replace(Some(0.0));
            imp.phase.replace(imp::AnimationPhase::Grow);
        }
        imp.first_frame_time.replace(None);

        let tick_id = self.add_tick_callback(clone!(
            #[strong(rename_to = this)]
            self,
            move |_, clock| {
                let imp = this.imp();
                let frame_time = clock.frame_time();
                let Some(first_frame_time) = imp.first_frame_time.get() else {
                    imp.first_frame_time.set(Some(frame_time));
                    return glib::ControlFlow::Continue;
                };
                if frame_time < first_frame_time {
                    warn!("Frame clock going backwards");
                    return glib::ControlFlow::Continue;
                }

                let elapsed = (frame_time - first_frame_time) as f64;
                let progress = (elapsed / ANIMATION_USECS).clamp(0.0, 1.0);

                match imp.phase.get() {
                    imp::AnimationPhase::Shrink => {
                        if progress >= 1.0 {
                            let next_peaks = imp.next_peaks.take();
                            imp.peaks.replace(next_peaks);
                            imp.first_frame_time.replace(None);
                            this.queue_resize();

                            if imp.peaks.borrow().is_some() {
                                // Start growing the new waveform from the
                                // centre line, without drawing it at full
                                // height for a frame.
                                imp.animation_from.set(0.0);
                                imp.factor.replace(Some(0.0));
                                imp.phase.replace(imp::AnimationPhase::Grow);
                                this.queue_draw();
                                return glib::ControlFlow::Continue;
                            }

                            imp.factor.replace(None);
                            imp.phase.replace(imp::AnimationPhase::Idle);
                            imp.tick_id.replace(None);
                            return glib::ControlFlow::Break;
                        }

                        let factor = imp.animation_from.get() * (1.0 - ease_out_cubic(progress));
                        imp.factor.replace(Some(factor));
                        this.queue_draw();
                    }
                    imp::AnimationPhase::Grow => {
                        if progress >= 1.0 {
                            imp.factor.replace(None);
                            imp.first_frame_time.replace(None);
                            imp.phase.replace(imp::AnimationPhase::Idle);
                            imp.tick_id.replace(None);
                            this.queue_resize();
                            return glib::ControlFlow::Break;
                        }

                        let factor = imp.animation_from.get()
                            + (1.0 - imp.animation_from.get()) * ease_out_cubic(progress);
                        imp.factor.replace(Some(factor));
                        this.queue_draw();
                    }
                    imp::AnimationPhase::Idle => {
                        imp.tick_id.replace(None);
                        return glib::ControlFlow::Break;
                    }
                }

                glib::ControlFlow::Continue
            }
        ));

        imp.tick_id.replace(Some(tick_id));
        self.queue_resize();
    }

    pub fn set_position(&self, position: f64) {
        let pos = position.clamp(0.0, 1.0);
        self.imp().position.replace(pos);
        self.update_property(&[gtk::accessible::Property::ValueNow(pos)]);
        self.queue_draw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn waveform_reuses_bars_until_the_width_changes() {
        let waveform = WaveformBars::new(Rc::new(vec![(0.25, 0.5), (0.5, 1.0)]));
        {
            let wide = waveform.bars(12);
            assert_eq!(&*wide, &[PeakPair::new(0.25, 1.0), PeakPair::new(0.5, 2.0)]);
            assert_eq!(wide.as_ptr(), waveform.bars(12).as_ptr());
        }
        assert_eq!(&*waveform.bars(4), &[PeakPair::new(0.375, 1.5)]);
    }
}
