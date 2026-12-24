//! The Inspector's Quick edit section: the few properties most people change
//! for the selected clip kind, shown ahead of the full parameter list
//! (ux-audit 2.10, "click-to-edit"). A new selection scrolls the Inspector to
//! the top and flashes the section briefly (see [`Editor::set_selection`]);
//! the full parameter list stays below in its existing groups.

use super::fields::{
    EnumChoice, RowLabel, field_to_display, fit_label, is_gain_target, is_multiline_param,
    scrub_step, short_label,
};
use super::inspector_units::is_animatable;
use super::support::{
    field_display_value, field_model_value, field_step, field_value, plugin_param_visible,
};
use super::*;
use crate::inspector::{self, ParamModel};
use crate::style::{self, color, hex};

/// How long the Quick edit highlight takes to fade after a new selection.
const QUICK_EDIT_FLASH_MS: u64 = 1000;

/// The plugin parameters the Quick edit section leads with, in order. Shapes
/// pick their own set below (their size fields depend on the shape kind).
const QUICK_PLUGIN_PARAMS: &[(&str, &[&str])] = &[
    ("org.animathio.text", &["text", "font_size", "color"]),
    ("org.animathio.latex", &["source", "color", "size"]),
    (
        "org.animathio.math-3d",
        &[
            "object", "size", "color", "rotate_x", "rotate_y", "rotate_z", "phi", "theta", "axes",
        ],
    ),
];

/// The Quick edit label of the clip transform's 2D rotation. A math-3d clip
/// spins the object itself through its `Rotate X/Y/Z` fields above and orbits
/// the scene through `Camera phi/theta`, and a bare `Rotation` was read as the
/// object spin while it turns the whole rendered clip (ux report), so the row
/// spells out what it rotates.
fn clip_rotation_label(clip: &Clip) -> &'static str {
    match &clip.kind {
        ClipKind::Plugin { plugin_id, .. } if plugin_id == "org.animathio.math-3d" => {
            "Clip rotation"
        }
        _ => "Rotation",
    }
}

impl Editor {
    /// How far the Quick edit highlight has faded (0 fresh, 1 gone), or `None`
    /// while it is off: no recent selection, or Reduce motion is on.
    pub(super) fn quick_edit_flash_progress(&self) -> Option<f32> {
        if self.preferences.reduce_motion {
            return None;
        }
        let started = self.quick_edit_flash?;
        let elapsed = started.elapsed().as_secs_f32();
        let total = QUICK_EDIT_FLASH_MS as f32 / 1000.;
        (elapsed < total).then_some(elapsed / total)
    }

    /// The Quick edit section for the selected clip: its kind's most-used
    /// parameters first, then Position, Scale, Rotation and Opacity for every
    /// visual clip. `None` hides the section (nothing to lead with, for
    /// example a plugin clip whose plugin is not loaded).
    pub(super) fn quick_edit_section(
        &mut self,
        id: ClipId,
        clip: &Clip,
        flash: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let rows = self.quick_edit_rows(id, clip, window, cx);
        if rows.is_empty() {
            return None;
        }
        let content = div().flex().flex_col().children(rows);
        let section =
            self.section_with_icon("quick", "Quick edit", Some(IconName::Zap), content, cx);
        Some(match flash {
            // An accent outline that fades over [`QUICK_EDIT_FLASH_MS`], so the
            // eye lands on the section a click just revealed.
            Some(progress) => div()
                .debug_selector(|| "section-quick-flash".into())
                .flex()
                .flex_col()
                .border_1()
                .border_color(hex(color::ACCENT).alpha(1. - progress))
                .rounded(px(style::radius::CARD))
                .child(section),
            None => section,
        })
    }

    /// The Quick edit rows of one selected clip.
    fn quick_edit_rows(
        &mut self,
        id: ClipId,
        clip: &Clip,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows: Vec<AnyElement> = Vec::new();
        if let ClipKind::Plugin { plugin_id, .. } = &clip.kind {
            rows.extend(self.quick_plugin_rows(id, plugin_id, window, cx));
        }
        if matches!(clip.kind, ClipKind::Image(_) | ClipKind::Video(_)) {
            rows.push(
                self.quick_fit_row(id, clip.fit, window, cx)
                    .into_any_element(),
            );
        }
        for row in self.quick_transform_rows(id, window, cx) {
            rows.push(row.into_any_element());
        }
        rows.push(
            self.quick_number_row(
                id,
                Field::Transform(TransformProperty::Opacity),
                "Opacity",
                inspector::sampled_numeric(
                    clip,
                    &Target::Transform(TransformProperty::Opacity),
                    self.position,
                    clip.transform.opacity,
                ),
                Some(("slider", 0., 1., 0.01)),
                window,
                cx,
            )
            .into_any_element(),
        );
        rows
    }

    /// A plugin clip's own Quick edit rows: its quick set in order with the
    /// visibility rules applied; `width`/`height` share one row as in the full
    /// list. An unloaded plugin has no schema, so nothing leads.
    fn quick_plugin_rows(
        &mut self,
        id: ClipId,
        plugin_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(descriptor) = self
            .plugins
            .iter()
            .find(|plugin| plugin.id == plugin_id)
            .cloned()
        else {
            return Vec::new();
        };
        let models = descriptor.models();
        let wanted: &[&str] = if plugin_id == "org.animathio.shapes" {
            match self.plugin_text_value(id, "shape", "rect").as_str() {
                "polygon" | "star" => &["fill", "stroke", "stroke_width", "radius"],
                "path" => &["fill", "stroke", "stroke_width"],
                _ => &["fill", "stroke", "stroke_width", "width", "height"],
            }
        } else {
            QUICK_PLUGIN_PARAMS
                .iter()
                .find(|(known, _)| *known == plugin_id)
                .map_or(&[], |(_, params)| *params)
        };
        if wanted.is_empty() {
            return Vec::new();
        }
        // Visibility needs other parameters' values, which borrows `self`;
        // resolve it before the loop builds rows mutably.
        let value_of = |name: &str| {
            self.plugin_opaque(id, name)
                .and_then(|value| value.as_str().map(str::to_owned))
        };
        let visible: Vec<&str> = wanted
            .iter()
            .copied()
            .filter(|name| plugin_param_visible(plugin_id, name, value_of))
            .collect();
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut rest = visible.as_slice();
        while let Some((name, tail)) = rest.split_first() {
            rest = tail;
            let Some(model) = models.iter().find(|model| model.id() == *name) else {
                continue;
            };
            if *name == "width"
                && rest.first() == Some(&"height")
                && let Some(height) = models.iter().find(|model| model.id() == "height")
            {
                rows.push(
                    self.quick_pair_row(id, "Size", model, height, window, cx)
                        .into_any_element(),
                );
                rest = &rest[1..];
                continue;
            }
            rows.push(
                self.quick_plugin_row(id, plugin_id, model, window, cx)
                    .into_any_element(),
            );
        }
        rows
    }

    /// One Quick edit row for a plugin parameter: the full-list row's controls
    /// under `q`-prefixed widget keys, so the same parameter can appear twice
    /// without sharing input state.
    fn quick_plugin_row(
        &mut self,
        id: ClipId,
        plugin_id: &str,
        model: &ParamModel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let name = model.id().to_owned();
        let target = Target::Param(name.clone());
        let has_keys = self
            .find_clip(id)
            .is_some_and(|clip| clip.animations.iter().any(|a| a.target == target));
        let diamond = (is_animatable(model) || has_keys)
            .then(|| self.row_diamond_suffix(id, &target, "q", cx));
        let label = RowLabel::shortened(short_label(model.label()), model.label().to_owned());
        let key = format!("c{}:q", id.0);
        let control = match model {
            ParamModel::Number { step, .. } => {
                let value = self.plugin_number_display_value(id, &name);
                let step = if self.font_size_units(id, &name).is_some() {
                    &0.5
                } else {
                    step
                };
                let number = self.number_control(
                    &format!("{key}:pn:{name}"),
                    InputTarget::PluginNumber {
                        id,
                        name: name.clone(),
                    },
                    value,
                    *step,
                    window,
                    cx,
                );
                Self::param_row(
                    diamond,
                    Self::scrub_label_full(
                        &format!("{key}:pn:{name}"),
                        short_label(model.label()),
                        model.label(),
                        InputTarget::PluginNumber {
                            id,
                            name: name.clone(),
                        },
                        value,
                        *step,
                        cx,
                    ),
                    number,
                    cx,
                )
            }
            ParamModel::Color { default, .. } => {
                let color = self.plugin_color_value(
                    id,
                    &name,
                    [default.r, default.g, default.b, default.a],
                );
                Self::param_row(
                    diamond,
                    label,
                    self.color_control_keyed(
                        format!("{key}:color:{name}"),
                        id,
                        &name,
                        color,
                        window,
                        cx,
                    ),
                    cx,
                )
            }
            ParamModel::Text { default, .. } => {
                let value = self.plugin_text_value(id, &name, default);
                if is_multiline_param(&name, default, &value) {
                    // Label on its own line so the editor can use the full
                    // inspector width, as in the full list.
                    let editor = self.textarea_control_keyed(
                        format!("{key}:pta:{name}"),
                        id,
                        &name,
                        &value,
                        window,
                        cx,
                    );
                    return div()
                        .flex()
                        .flex_col()
                        .debug_selector(move || format!("quick-param-{name}"))
                        .child(Self::param_row(diamond, label, div(), cx))
                        .child(div().px_2().pb_1().w_full().child(editor));
                }
                Self::param_row(
                    diamond,
                    label,
                    self.text_control(
                        &format!("{key}:pt:{name}"),
                        InputTarget::PluginText {
                            id,
                            name: name.clone(),
                        },
                        &value,
                        window,
                        cx,
                    ),
                    cx,
                )
            }
            ParamModel::Enum {
                options, default, ..
            } => {
                let current = self.plugin_text_value(id, &name, default);
                Self::param_row(
                    diamond,
                    label,
                    self.enum_control_keyed(
                        format!("{key}:enum:{name}"),
                        id,
                        plugin_id,
                        &name,
                        options,
                        &current,
                        window,
                        cx,
                    ),
                    cx,
                )
            }
            ParamModel::Bool { default, .. } => {
                let value = self.plugin_bool_value(id, &name, *default);
                Self::param_row(
                    diamond,
                    label,
                    Self::bool_control_keyed(id, &name, "q", value, cx),
                    cx,
                )
            }
            // Points and asset pickers stay in the full list.
            ParamModel::Point { .. } | ParamModel::Asset { .. } => return div(),
        };
        control.debug_selector(move || format!("quick-param-{name}"))
    }

    /// Two plugin numbers that belong together (`width`/`height`) share one
    /// Quick edit row, as in the full list.
    fn quick_pair_row(
        &mut self,
        id: ClipId,
        label: &'static str,
        a: &ParamModel,
        b: &ParamModel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let (ParamModel::Number { step: step_a, .. }, ParamModel::Number { step: step_b, .. }) =
            (a, b)
        else {
            return div();
        };
        let (name_a, name_b) = (a.id().to_owned(), b.id().to_owned());
        let value_a = self.plugin_number_display_value(id, &name_a);
        let value_b = self.plugin_number_display_value(id, &name_b);
        let left = self.number_control_flex(
            &format!("c{}:q:pn:{name_a}", id.0),
            InputTarget::PluginNumber {
                id,
                name: name_a.clone(),
            },
            value_a,
            *step_a,
            "W",
            window,
            cx,
        );
        let right = self.number_control_flex(
            &format!("c{}:q:pn:{name_b}", id.0),
            InputTarget::PluginNumber {
                id,
                name: name_b.clone(),
            },
            value_b,
            *step_b,
            "H",
            window,
            cx,
        );
        let targets = [Target::Param(name_a), Target::Param(name_b)];
        let keyed = self.find_clip(id).is_some_and(|clip| {
            targets
                .iter()
                .any(|target| clip.animations.iter().any(|a| &a.target == target))
        });
        let diamond = (is_animatable(a) || keyed)
            .then(|| self.row_diamond_pair_suffix(id, &targets, "q", label, cx));
        Self::param_row_pair(diamond, label, left, right, cx)
            .debug_selector(move || format!("quick-param-{label}"))
    }

    /// The Fit choice for an image or video clip, as a dropdown (the full
    /// list's segmented control keeps its own widget state).
    fn quick_fit_row(
        &mut self,
        id: ClipId,
        current: Fit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let key = format!("c{}:q:fit", id.0);
        let control = self.choice_select(
            key,
            current.name(),
            || {
                Fit::ALL
                    .iter()
                    .map(|fit| EnumChoice {
                        value: fit.name().to_owned(),
                        label: fit_label(*fit).to_owned(),
                    })
                    .collect()
            },
            move |this, value, cx| {
                if let Some(fit) = Fit::parse(value) {
                    this.set_clip_fit(id, fit, cx);
                }
            },
            window,
            cx,
        );
        Self::param_row_flush(RowLabel::text("Fit"), control)
            .debug_selector(|| "quick-param-Fit".to_owned())
    }

    /// Position, Scale and the rotation row under `q` keys, mirroring the
    /// Transform section's rows (without its Fit row, which Quick edit lists
    /// first). The rotation row's label names the clip ([`clip_rotation_label`]),
    /// so a math-3d clip does not read it as its object spin.
    fn quick_transform_rows(
        &mut self,
        id: ClipId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Div> {
        let Some(clip) = self.find_clip(id).cloned() else {
            return Vec::new();
        };
        let position = self.position;
        let sampled = |field: &Field| {
            let target = match field {
                Field::Transform(property) => Target::Transform(*property),
                Field::Param(name) => Target::Param(name.clone()),
            };
            inspector::sampled_numeric(
                &clip,
                &target,
                position,
                field_model_value(field, field_value(&clip, field)),
            )
        };
        let mut rows: Vec<Div> = Vec::new();
        for (label, a, b) in [
            ("Position", TransformProperty::X, TransformProperty::Y),
            (
                "Scale",
                TransformProperty::ScaleX,
                TransformProperty::ScaleY,
            ),
        ] {
            let (field_a, field_b) = (Field::Transform(a), Field::Transform(b));
            let (value_a, value_b) = (
                field_display_value(&field_a, sampled(&field_a)),
                field_display_value(&field_b, sampled(&field_b)),
            );
            let (step_a, step_b) = (field_step(&field_a), field_step(&field_b));
            let key = |field: &Field| match field {
                Field::Transform(property) => format!("c{}:q:f:{property:?}", id.0),
                Field::Param(name) => format!("c{}:q:p:{name}", id.0),
            };
            let left = self.number_control_flex(
                &key(&field_a),
                InputTarget::Field { id, field: field_a },
                value_a,
                step_a,
                "X",
                window,
                cx,
            );
            let right = self.number_control_flex(
                &key(&field_b),
                InputTarget::Field { id, field: field_b },
                value_b,
                step_b,
                "Y",
                window,
                cx,
            );
            let targets = [Target::Transform(a), Target::Transform(b)];
            let diamond = self.row_diamond_pair_suffix(id, &targets, "q", label, cx);
            rows.push(
                Self::param_row_pair(Some(diamond), label, left, right, cx)
                    .debug_selector(move || format!("quick-param-{label}")),
            );
        }
        let rotation = Field::Transform(TransformProperty::Rotation);
        let value = field_display_value(&rotation, sampled(&rotation));
        rows.push(self.quick_number_row(
            id,
            rotation,
            clip_rotation_label(&clip),
            value,
            None,
            window,
            cx,
        ));
        rows
    }

    /// One Quick edit numeric row (Rotation, Opacity): the same controls as
    /// [`Self::number_row`] under a `q` key. `value` follows its convention:
    /// degrees for rotation, model units otherwise.
    fn quick_number_row(
        &mut self,
        id: ClipId,
        field: Field,
        label: &str,
        value: f64,
        slider: Option<(&'static str, f64, f64, f64)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let key = match &field {
            Field::Transform(property) => format!("c{}:q:f:{property:?}", id.0),
            Field::Param(name) => format!("c{}:q:p:{name}", id.0),
        };
        let input_target = InputTarget::Field {
            id,
            field: field.clone(),
        };
        let step = if is_gain_target(&input_target) {
            1.0
        } else {
            field_step(&field)
        };
        let control = self.number_control(&key, input_target.clone(), value, step, window, cx);
        let control = match slider {
            Some((slider_key, min, max, slider_step)) => {
                let slider = self.range_slider_control(
                    &format!("{key}:{slider_key}"),
                    Some(input_target.clone()),
                    field_to_display(&input_target, value),
                    (min, max, slider_step),
                    window,
                    cx,
                );
                Self::slider_field_row(Some(slider), control)
            }
            None => control,
        };
        let target = match &field {
            Field::Transform(property) => Target::Transform(*property),
            Field::Param(name) => Target::Param(name.clone()),
        };
        let diamond = self.row_diamond_suffix(id, &target, "q", cx);
        let scrub = Self::scrub_label(
            &key,
            label.to_owned(),
            input_target.clone(),
            field_to_display(&input_target, value),
            scrub_step(&input_target, step),
            cx,
        );
        Self::param_row(Some(diamond), scrub, control, cx)
            .debug_selector(move || format!("quick-param-{label}"))
    }
}
