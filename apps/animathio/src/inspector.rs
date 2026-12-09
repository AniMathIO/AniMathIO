//! Schema → inspector model mapping and the command construction rules shared by
//! the plugin inspector and the keyframe UI. Everything here is pure data so the
//! mapping and edit rules are unit-testable without a GPUI context.

use std::collections::BTreeMap;

use animathio_core::{
    Clip, Command, Interpolation, Keyframe, ParamValue, Target, Time, Transform, TransformProperty,
};
use animathio_plugin_api::{
    ColorValue, ControlWidget, InspectorParam, InspectorSchema, PointValue,
};
use serde_json::json;

/// A resolved, UI-agnostic description of one inspectable plugin parameter.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ParamModel {
    /// Continuous numeric value.
    Number {
        id: String,
        label: String,
        min: f64,
        max: f64,
        step: f64,
        default: f64,
    },
    Color {
        id: String,
        label: String,
        default: ColorValue,
    },
    Text {
        id: String,
        label: String,
        default: String,
    },
    Enum {
        id: String,
        label: String,
        options: Vec<String>,
        default: String,
    },
    Bool {
        id: String,
        label: String,
        default: bool,
    },
    Point {
        id: String,
        label: String,
        default: PointValue,
    },
    Asset {
        id: String,
        label: String,
        media_type: String,
        default: Option<String>,
    },
}

impl ParamModel {
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Number { id, .. }
            | Self::Color { id, .. }
            | Self::Text { id, .. }
            | Self::Enum { id, .. }
            | Self::Bool { id, .. }
            | Self::Point { id, .. }
            | Self::Asset { id, .. } => id,
        }
    }

    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Number { label, .. }
            | Self::Color { label, .. }
            | Self::Text { label, .. }
            | Self::Enum { label, .. }
            | Self::Bool { label, .. }
            | Self::Point { label, .. }
            | Self::Asset { label, .. } => label,
        }
    }
}

/// A clip-source plugin the Add menu and inspector can render.
#[derive(Clone, Debug)]
pub(crate) struct PluginDescriptor {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) schema: InspectorSchema,
}

impl PluginDescriptor {
    pub(crate) fn models(&self) -> Vec<ParamModel> {
        models_from_schema(&self.schema)
    }
}

/// Map a plugin inspector schema to the editor's control models.
pub(crate) fn models_from_schema(schema: &InspectorSchema) -> Vec<ParamModel> {
    schema.params.iter().map(model_from_param).collect()
}

fn model_from_param(param: &InspectorParam) -> ParamModel {
    match &param.widget {
        ControlWidget::Slider(slider) => ParamModel::Number {
            id: param.id.clone(),
            label: param.label.clone(),
            min: slider.min,
            max: slider.max,
            step: slider.step,
            default: slider.default,
        },
        ControlWidget::ColorPicker { default } => ParamModel::Color {
            id: param.id.clone(),
            label: param.label.clone(),
            default: *default,
        },
        ControlWidget::TextInput { default } => ParamModel::Text {
            id: param.id.clone(),
            label: param.label.clone(),
            default: default.clone(),
        },
        ControlWidget::Dropdown { options, default } => ParamModel::Enum {
            id: param.id.clone(),
            label: param.label.clone(),
            options: options.clone(),
            default: default.clone(),
        },
        ControlWidget::Toggle { default } => ParamModel::Bool {
            id: param.id.clone(),
            label: param.label.clone(),
            default: *default,
        },
        ControlWidget::Point2D { default } => ParamModel::Point {
            id: param.id.clone(),
            label: param.label.clone(),
            default: *default,
        },
        ControlWidget::AssetPicker {
            media_type,
            default_asset,
        } => ParamModel::Asset {
            id: param.id.clone(),
            label: param.label.clone(),
            media_type: media_type.clone(),
            default: default_asset.clone(),
        },
    }
}

/// Default numeric base params and opaque JSON params for a freshly inserted clip.
pub(crate) fn default_params(
    models: &[ParamModel],
) -> (BTreeMap<String, ParamValue>, serde_json::Value) {
    let mut numeric = BTreeMap::new();
    let mut opaque = serde_json::Map::new();
    for model in models {
        match model {
            ParamModel::Number { id, default, .. } => {
                numeric.insert(id.clone(), (*default).into());
            }
            ParamModel::Color { id, default, .. } => {
                opaque.insert(
                    id.clone(),
                    json!([default.r, default.g, default.b, default.a]),
                );
            }
            ParamModel::Text { id, default, .. } | ParamModel::Enum { id, default, .. } => {
                opaque.insert(id.clone(), json!(default));
            }
            ParamModel::Bool { id, default, .. } => {
                opaque.insert(id.clone(), json!(default));
            }
            ParamModel::Point { id, default, .. } => {
                opaque.insert(id.clone(), json!([default.x, default.y]));
            }
            ParamModel::Asset { id, default, .. } => {
                opaque.insert(
                    id.clone(),
                    default
                        .as_ref()
                        .map_or(serde_json::Value::Null, |value| json!(value)),
                );
            }
        }
    }
    (numeric, serde_json::Value::Object(opaque))
}

/// Starting values for an element added from the library. The manifest defaults keep old
/// projects stable (absolute pixels), so a fresh formula opts into resolution-independent
/// sizing here: it reads the same on a 16:9 and a 9:16 canvas.
pub(crate) fn element_defaults(
    plugin_id: &str,
    numeric: &mut BTreeMap<String, ParamValue>,
    opaque: &mut serde_json::Value,
) {
    if plugin_id != "org.animathio.latex" {
        return;
    }
    numeric.insert("size".into(), 14.0.into());
    if let Some(map) = opaque.as_object_mut() {
        map.insert("source".into(), json!(r"e^{i\pi} + 1 = 0"));
        map.insert("units".into(), json!("percent"));
    }
}

/// Interpret legacy opaque JSON with the schema, retaining enum/asset identity.
pub(crate) fn model_value(model: &ParamModel, value: Option<&serde_json::Value>) -> ParamValue {
    match model {
        ParamModel::Number { default, .. } => value
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(*default)
            .into(),
        ParamModel::Color { default, .. } => {
            let fallback = [default.r, default.g, default.b, default.a];
            let rgba = value
                .and_then(crate::editor::color_from_json)
                .unwrap_or(fallback);
            ParamValue::from_srgba(rgba)
        }
        ParamModel::Point { default, .. } => ParamValue::Point(
            value
                .and_then(crate::editor::point_from_json)
                .map_or([f64::from(default.x), f64::from(default.y)], |v| {
                    v.map(f64::from)
                }),
        ),
        ParamModel::Bool { default, .. } => ParamValue::Bool(
            value
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(*default),
        ),
        ParamModel::Text { default, .. } => ParamValue::String(
            value
                .and_then(serde_json::Value::as_str)
                .unwrap_or(default)
                .to_owned(),
        ),
        ParamModel::Enum { default, .. } => ParamValue::Enum(
            value
                .and_then(serde_json::Value::as_str)
                .unwrap_or(default)
                .to_owned(),
        ),
        ParamModel::Asset { default, .. } => ParamValue::AssetRef(
            value
                .map_or(default.as_deref(), serde_json::Value::as_str)
                .and_then(|v| v.to_owned().try_into().ok()),
        ),
    }
}

pub(crate) fn sampled_param(
    clip: &Clip,
    name: &str,
    playhead: Time,
    base: ParamValue,
) -> ParamValue {
    clip.animations
        .iter()
        .find(|a| a.target == Target::Param(name.to_owned()))
        .and_then(|a| a.keys.sample(clip_local_time(clip, playhead)))
        .or_else(|| clip.params.get(name).cloned())
        .unwrap_or(base)
}

pub(crate) fn param_edit_command(
    clip: &Clip,
    name: String,
    value: ParamValue,
    playhead: Time,
) -> Command {
    if name == "text"
        && let ParamValue::String(text) = &value
        && let Some(command) = animathio_control::caption_text_edit_command(clip, text)
    {
        return command;
    }
    let target = Target::Param(name.clone());
    let local = clip_local_time(clip, playhead);
    if clip.animations.iter().any(|a| a.target == target) {
        Command::AddKeyframe {
            id: clip.id,
            target: target.clone(),
            time: local,
            keyframe: Keyframe {
                value,
                interpolation: keyframe_interpolation(clip, &target, local)
                    .unwrap_or(Interpolation::Linear),
            },
        }
    } else {
        Command::SetPluginParam {
            id: clip.id,
            name,
            value: Some(value),
        }
    }
}

pub(crate) fn param_toggle_command(
    clip: &Clip,
    name: String,
    playhead: Time,
    base: ParamValue,
) -> Command {
    let target = Target::Param(name.clone());
    if keyframed(clip, &target, playhead) {
        Command::RemoveKeyframe {
            id: clip.id,
            target,
            time: clip_local_time(clip, playhead),
        }
    } else {
        Command::AddKeyframe {
            id: clip.id,
            target,
            time: clip_local_time(clip, playhead),
            keyframe: Keyframe {
                value: sampled_param(clip, &name, playhead, base),
                interpolation: Interpolation::Linear,
            },
        }
    }
}

/// The base numeric value for a target without applying keyframes.
pub(crate) fn numeric_base(clip: &Clip, target: &Target) -> f64 {
    match target {
        Target::Param(name) => clip
            .params
            .get(name)
            .and_then(ParamValue::as_number)
            .unwrap_or(0.0),
        Target::Transform(property) => transform_value(&clip.transform, *property),
        Target::Effect { effect, param } => clip
            .effects
            .iter()
            .chain(&clip.audio_effects)
            .find(|instance| instance.id == *effect)
            .and_then(|instance| instance.params.get(param))
            .copied()
            .unwrap_or(0.0),
    }
}

/// The sampled numeric value for a target at `playhead`, falling back to `base`.
pub(crate) fn sampled_numeric(clip: &Clip, target: &Target, playhead: Time, base: f64) -> f64 {
    let local = clip_local_time(clip, playhead);
    for animation in &clip.animations {
        if &animation.target == target
            && let Some(value) = animation.keys.sample(local)
        {
            return value.as_number().unwrap_or(base);
        }
    }
    base
}

/// Whether a keyframe exists for `target` at the playhead.
pub(crate) fn keyframed(clip: &Clip, target: &Target, playhead: Time) -> bool {
    let local = clip_local_time(clip, playhead);
    clip.animations
        .iter()
        .any(|animation| &animation.target == target && animation.keys.keys().contains_key(&local))
}

/// The interpolation of the keyframe at `local`, if any.
pub(crate) fn keyframe_interpolation(
    clip: &Clip,
    target: &Target,
    local: Time,
) -> Option<Interpolation> {
    clip.animations.iter().find_map(|animation| {
        (animation.target == *target)
            .then(|| {
                animation
                    .keys
                    .keys()
                    .get(&local)
                    .map(|key| key.interpolation)
            })
            .flatten()
    })
}

/// Build the command for toggling a keyframe at the playhead. Toggling on keeps
/// the current sampled value so there is no jump; toggling off removes it.
pub(crate) fn keyframe_toggle_command(clip: &Clip, target: Target, playhead: Time) -> Command {
    let local = clip_local_time(clip, playhead);
    if keyframed(clip, &target, playhead) {
        Command::RemoveKeyframe {
            id: clip.id,
            target,
            time: local,
        }
    } else {
        let value = sampled_numeric(clip, &target, playhead, numeric_base(clip, &target));
        Command::AddKeyframe {
            id: clip.id,
            target,
            time: local,
            keyframe: Keyframe {
                value: value.into(),
                interpolation: Interpolation::Linear,
            },
        }
    }
}

/// Build the command for editing a numeric value. When the target has an animation,
/// the edit updates or creates a keyframe at the playhead; otherwise it sets the base.
pub(crate) fn numeric_edit_command(
    clip: &Clip,
    target: Target,
    value: f64,
    playhead: Time,
) -> Command {
    let local = clip_local_time(clip, playhead);
    if clip.animations.iter().any(|a| a.target == target) {
        let interpolation =
            keyframe_interpolation(clip, &target, local).unwrap_or(Interpolation::Linear);
        Command::AddKeyframe {
            id: clip.id,
            target,
            time: local,
            keyframe: Keyframe {
                value: value.into(),
                interpolation,
            },
        }
    } else {
        match &target {
            Target::Param(name) => Command::SetParam {
                id: clip.id,
                name: name.clone(),
                value: Some(value),
            },
            Target::Effect { effect, param } => Command::SetEffectParam {
                id: clip.id,
                effect: *effect,
                name: param.clone(),
                value: Some(value),
            },
            Target::Transform(property) => Command::SetTransform {
                id: clip.id,
                transform: with_transform(clip.transform, *property, value),
            },
        }
    }
}

/// Commands that set several transform properties at once. Animated
/// properties get a keyframe at the playhead; the rest are merged into a single
/// `SetTransform`, so they cannot overwrite each other.
pub(crate) fn transform_edit_commands(
    clip: &Clip,
    values: &[(TransformProperty, f64)],
    playhead: Time,
) -> Vec<Command> {
    let mut commands = Vec::new();
    let mut base = clip.transform;
    let mut plain = false;
    for (property, value) in values {
        let target = Target::Transform(*property);
        if clip.animations.iter().any(|a| a.target == target) {
            commands.push(numeric_edit_command(clip, target, *value, playhead));
        } else {
            base = with_transform(base, *property, *value);
            plain = true;
        }
    }
    if plain {
        commands.push(Command::SetTransform {
            id: clip.id,
            transform: base,
        });
    }
    commands
}

/// Build the command that sets a keyframe's outgoing interpolation in place.
pub(crate) fn interpolation_command(
    clip: &Clip,
    target: Target,
    local: Time,
    interpolation: Interpolation,
) -> Option<Command> {
    let value = clip.animations.iter().find_map(|animation| {
        (animation.target == target)
            .then(|| {
                animation
                    .keys
                    .keys()
                    .get(&local)
                    .map(|key| key.value.clone())
            })
            .flatten()
    })?;
    Some(Command::AddKeyframe {
        id: clip.id,
        target,
        time: local,
        keyframe: Keyframe {
            value,
            interpolation,
        },
    })
}

/// Clip-local time for a timeline playhead, clamped to nonnegative ticks.
pub(crate) fn clip_local_time(clip: &Clip, playhead: Time) -> Time {
    Time(playhead.0.saturating_sub(clip.range.start.0).max(0))
}

fn transform_value(transform: &Transform, property: TransformProperty) -> f64 {
    match property {
        TransformProperty::X => transform.x,
        TransformProperty::Y => transform.y,
        TransformProperty::ScaleX => transform.scale_x,
        TransformProperty::ScaleY => transform.scale_y,
        TransformProperty::Rotation => transform.rotation,
        TransformProperty::Opacity => transform.opacity,
    }
}

pub(crate) fn with_transform(
    mut transform: Transform,
    property: TransformProperty,
    value: f64,
) -> Transform {
    match property {
        TransformProperty::X => transform.x = value,
        TransformProperty::Y => transform.y = value,
        TransformProperty::ScaleX => transform.scale_x = value,
        TransformProperty::ScaleY => transform.scale_y = value,
        TransformProperty::Rotation => transform.rotation = value,
        TransformProperty::Opacity => transform.opacity = value,
    }
    transform
}

#[cfg(test)]
mod tests {
    use super::*;
    use animathio_core::{ClipId, ClipKind, TimeRange, Track, TrackId};
    use animathio_plugin_api::InspectorSchema;

    #[test]
    fn audio_effect_diamond_uses_its_parameter_value() {
        let mut clip = clip_with_params();
        let effect = animathio_core::EffectId(99);
        clip.audio_effects.push(animathio_core::EffectInstance::new(
            effect,
            "test",
            "gain",
            std::collections::BTreeMap::from([("amount".to_owned(), 0.75)]),
        ));
        let target = Target::Effect {
            effect,
            param: "amount".into(),
        };
        assert_eq!(numeric_base(&clip, &target), 0.75);
        let command = keyframe_toggle_command(&clip, target, Time(5));
        assert!(
            matches!(command, Command::AddKeyframe { keyframe, .. } if keyframe.value == ParamValue::Number(0.75))
        );
    }

    fn clip_with_params() -> Clip {
        let mut clip = Clip::new(
            ClipId(1),
            ClipKind::Plugin {
                plugin_id: "org.animathio.test".into(),
                params: json!({ "align": "center", "opaque": true }),
            },
            TimeRange::new(Time(0), Time(100)).unwrap(),
        );
        clip.params.insert("radius".into(), 5.0.into());
        clip
    }

    fn number_model() -> ParamModel {
        ParamModel::Number {
            id: "radius".into(),
            label: "Radius".into(),
            min: 0.0,
            max: 100.0,
            step: 1.0,
            default: 10.0,
        }
    }

    #[test]
    fn transform_edit_merges_plain_properties_and_keys_animated_ones() {
        let mut clip = clip_with_params();
        clip.transform.scale_x = 0.5;
        let plain = transform_edit_commands(
            &clip,
            &[(TransformProperty::X, 0.7), (TransformProperty::Y, 0.2)],
            Time(0),
        );
        let [Command::SetTransform { transform, .. }] = plain.as_slice() else {
            panic!("plain properties must collapse into one SetTransform: {plain:?}");
        };
        assert!((transform.x - 0.7).abs() < 1e-9 && (transform.y - 0.2).abs() < 1e-9);
        assert!((transform.scale_x - 0.5).abs() < 1e-9);
        clip.animations.push(animathio_core::Animation {
            target: Target::Transform(TransformProperty::Rotation),
            keys: animathio_core::Keyframes::default(),
        });
        let mixed = transform_edit_commands(
            &clip,
            &[
                (TransformProperty::Rotation, 1.0),
                (TransformProperty::X, 0.1),
            ],
            Time(0),
        );
        assert!(matches!(mixed[0], Command::AddKeyframe { .. }));
        assert!(matches!(mixed[1], Command::SetTransform { .. }));
    }

    #[test]
    fn maps_every_schema_widget_to_a_model() {
        let schema = InspectorSchema::new()
            .with_number("n", "N", 0.0, 1.0, 0.5, 0.1)
            .with_color(
                "c",
                "C",
                ColorValue {
                    r: 1,
                    g: 2,
                    b: 3,
                    a: 255,
                },
            )
            .with_string("s", "S", "hello")
            .with_enum("e", "E", vec!["a".into(), "b".into()], "a")
            .with_bool("b", "B", true)
            .with_point("p", "P", PointValue { x: 1.0, y: 2.0 })
            .with_asset_ref("a", "A", "image/*", None);

        let models = models_from_schema(&schema);
        assert_eq!(models.len(), 7);
        assert!(matches!(&models[0], ParamModel::Number { id, min: 0.0, .. } if id == "n"));
        assert!(matches!(&models[1], ParamModel::Color { id, .. } if id == "c"));
        assert!(
            matches!(&models[2], ParamModel::Text { id, default, .. } if id == "s" && default == "hello")
        );
        assert!(
            matches!(&models[3], ParamModel::Enum { id, options, .. } if id == "e" && options.len() == 2)
        );
        assert!(
            matches!(&models[4], ParamModel::Bool { id, default: true, label: _ } if id == "b")
        );
        assert!(matches!(&models[5], ParamModel::Point { id, .. } if id == "p"));
        assert!(matches!(&models[6], ParamModel::Asset { id, .. } if id == "a"));
    }

    #[test]
    fn new_latex_elements_size_relative_to_the_canvas() {
        let mut numeric = BTreeMap::new();
        let mut opaque = json!({"source": r"\frac{a}{b}", "units": "pixels"});
        element_defaults("org.animathio.latex", &mut numeric, &mut opaque);
        assert_eq!(opaque["units"], "percent");
        assert_eq!(numeric.get("size"), Some(&ParamValue::Number(14.0)));
        let mut other = json!({"units": "pixels"});
        element_defaults("org.animathio.text", &mut BTreeMap::new(), &mut other);
        assert_eq!(other["units"], "pixels");
    }

    #[test]
    fn default_params_split_numeric_and_opaque_values() {
        let models = vec![
            number_model(),
            ParamModel::Text {
                id: "text".into(),
                label: "Text".into(),
                default: "hi".into(),
            },
        ];
        let (numeric, opaque) = default_params(&models);
        assert_eq!(numeric.get("radius"), Some(&ParamValue::Number(10.0)));
        assert_eq!(opaque["text"], json!("hi"));
        assert!(opaque.get("radius").is_none());
    }

    #[test]
    fn keyframe_toggle_and_edit_map_to_the_right_commands() {
        let clip = clip_with_params();
        let target = Target::Param("radius".into());
        let playhead = Time(50);

        // Not keyframed: editing sets the base param; toggling adds a keyframe.
        let edit = numeric_edit_command(&clip, target.clone(), 20.0, playhead);
        assert_eq!(
            edit,
            Command::SetParam {
                id: ClipId(1),
                name: "radius".into(),
                value: Some(20.0),
            }
        );
        let toggle = keyframe_toggle_command(&clip, target.clone(), playhead);
        assert_eq!(
            toggle,
            Command::AddKeyframe {
                id: ClipId(1),
                target: target.clone(),
                time: Time(50),
                keyframe: Keyframe {
                    value: (5.0).into(),
                    interpolation: Interpolation::Linear,
                },
            }
        );

        // Applying the toggle makes the target keyframed at the playhead.
        let mut project = animathio_core::Project::default();
        Command::AddTrack {
            track: Track::new(TrackId(0), "t"),
            index: 0,
        }
        .apply(&mut project)
        .unwrap();
        Command::AddClip {
            track: TrackId(0),
            clip: clip.clone(),
        }
        .apply(&mut project)
        .unwrap();
        toggle.apply(&mut project).unwrap();
        let clip = &project.tracks()[0].clips()[&ClipId(1)];
        assert!(keyframed(clip, &target, playhead));

        // Editing now updates the keyframe at the playhead.
        let edit = numeric_edit_command(clip, target.clone(), 30.0, playhead);
        assert_eq!(
            edit,
            Command::AddKeyframe {
                id: ClipId(1),
                target: target.clone(),
                time: Time(50),
                keyframe: Keyframe {
                    value: (30.0).into(),
                    interpolation: Interpolation::Linear,
                },
            }
        );
    }
}

#[cfg(test)]
mod typed_tests {
    use super::*;
    use animathio_core::{ClipId, ClipKind, Project, TimeRange, Track, TrackId};

    #[test]
    fn every_widget_toggles_and_edits_a_typed_key_between_existing_keys() {
        let schema = InspectorSchema::new()
            .with_number("number", "Number", 0.0, 1.0, 0.5, 0.1)
            .with_color(
                "color",
                "Color",
                ColorValue {
                    r: 128,
                    g: 64,
                    b: 32,
                    a: 255,
                },
            )
            .with_string("text", "Text", "hello")
            .with_enum("enum", "Enum", vec!["a".into(), "b".into()], "a")
            .with_bool("bool", "Bool", true)
            .with_point("point", "Point", PointValue { x: 0.25, y: 0.75 })
            .with_asset_ref("asset", "Asset", "image/*", None);
        for model in models_from_schema(&schema) {
            let mut project = Project::default();
            if matches!(model, ParamModel::Asset { .. }) {
                Command::AddAsset {
                    id: animathio_core::AssetId::of(b"edited"),
                    asset: animathio_core::Asset {
                        name: "edited.png".into(),
                        media_type: "image/png".into(),
                    },
                }
                .apply(&mut project)
                .unwrap();
            }
            Command::AddTrack {
                track: Track::new(TrackId(0), "t"),
                index: 0,
            }
            .apply(&mut project)
            .unwrap();
            let mut clip = Clip::new(
                ClipId(0),
                ClipKind::Plugin {
                    plugin_id: "test".into(),
                    params: json!({}),
                },
                TimeRange::new(Time(100), Time(300)).unwrap(),
            );
            let base = model_value(&model, None);
            // Older clips can omit a parameter and use the plugin schema default.
            if matches!(model, ParamModel::Number { .. }) {
                clip.params.insert(model.id().to_owned(), base.clone());
            }
            Command::AddClip {
                track: TrackId(0),
                clip,
            }
            .apply(&mut project)
            .unwrap();
            let clip = &project.tracks()[0].clips()[&ClipId(0)];
            param_toggle_command(clip, model.id().to_owned(), Time(110), base.clone())
                .apply(&mut project)
                .unwrap();
            let clip = &project.tracks()[0].clips()[&ClipId(0)];
            let edited = match &base {
                ParamValue::Number(_) => ParamValue::Number(0.75),
                ParamValue::Color(_) => ParamValue::Color([0.25, 0.5, 0.75, 1.0]),
                ParamValue::Point(_) => ParamValue::Point([0.5, 0.25]),
                ParamValue::Bool(v) => ParamValue::Bool(!v),
                ParamValue::String(_) => ParamValue::String("edited".into()),
                ParamValue::Enum(_) => ParamValue::Enum("b".into()),
                ParamValue::AssetRef(_) => {
                    ParamValue::AssetRef(Some(animathio_core::AssetId::of(b"edited")))
                }
            };
            let command =
                param_edit_command(clip, model.id().to_owned(), edited.clone(), Time(150));
            let Command::AddKeyframe { time, keyframe, .. } = &command else {
                panic!("animated edit must insert a key")
            };
            assert_eq!(*time, Time(50));
            assert_eq!(keyframe.value, edited);
            command.apply(&mut project).unwrap();
            let clip = &project.tracks()[0].clips()[&ClipId(0)];
            assert!(keyframed(
                clip,
                &Target::Param(model.id().to_owned()),
                Time(150)
            ));
            assert_eq!(
                sampled_param(clip, model.id(), Time(150), base.clone()),
                edited
            );
        }
    }

    #[test]
    fn explicit_empty_asset_overrides_a_schema_default() {
        let asset = animathio_core::AssetId::of(b"default");
        let model = ParamModel::Asset {
            id: "a".into(),
            label: "Asset".into(),
            media_type: "image/*".into(),
            default: Some(asset.as_str().to_owned()),
        };
        assert_eq!(model_value(&model, None), ParamValue::AssetRef(Some(asset)));
        assert_eq!(
            model_value(&model, Some(&serde_json::Value::Null)),
            ParamValue::AssetRef(None)
        );
    }

    #[test]
    fn numeric_edit_between_keys_creates_key_and_preserves_existing_interpolation() {
        let mut project = Project::default();
        Command::AddTrack {
            track: Track::new(TrackId(0), "t"),
            index: 0,
        }
        .apply(&mut project)
        .unwrap();
        let mut clip = Clip::new(
            ClipId(0),
            ClipKind::Error("fixture".into()),
            TimeRange::new(Time(0), Time(100)).unwrap(),
        );
        clip.params.insert("n".into(), 0.0.into());
        Command::AddClip {
            track: TrackId(0),
            clip,
        }
        .apply(&mut project)
        .unwrap();
        let target = Target::Param("n".into());
        Command::AddKeyframe {
            id: ClipId(0),
            target: target.clone(),
            time: Time(10),
            keyframe: Keyframe {
                value: 1.0.into(),
                interpolation: Interpolation::EaseInOut,
            },
        }
        .apply(&mut project)
        .unwrap();
        for (time, expected) in [(10, Interpolation::EaseInOut), (50, Interpolation::Linear)] {
            let clip = &project.tracks()[0].clips()[&ClipId(0)];
            let command = numeric_edit_command(clip, target.clone(), 2.0, Time(time));
            assert!(
                matches!(&command, Command::AddKeyframe { keyframe, .. } if keyframe.interpolation == expected)
            );
            command.apply(&mut project).unwrap();
        }
    }
}

/// Nearest key on one property, in project ticks. Keys outside a trimmed clip
/// remain in the model but are not useful navigation targets in the inspector.
pub(crate) fn adjacent_key(
    clip: &Clip,
    target: &Target,
    playhead: Time,
    forward: bool,
) -> Option<Time> {
    clip.animations
        .iter()
        .filter(|animation| &animation.target == target)
        .flat_map(|animation| animation.keys.keys().keys())
        .filter_map(|local| local.0.checked_add(clip.range.start.0).map(Time))
        .filter(|time| *time >= clip.range.start && *time <= clip.range.end)
        .filter(|time| {
            if forward {
                *time > playhead
            } else {
                *time < playhead
            }
        })
        .reduce(|a, b| if forward { a.min(b) } else { a.max(b) })
}

/// Nearest key on any animated property of `clip`, in project ticks.
pub(crate) fn adjacent_clip_key(clip: &Clip, playhead: Time, forward: bool) -> Option<Time> {
    clip.animations
        .iter()
        .flat_map(|animation| animation.keys.keys().keys())
        .filter_map(|local| local.0.checked_add(clip.range.start.0).map(Time))
        .filter(|time| *time >= clip.range.start && *time <= clip.range.end)
        .filter(|time| {
            if forward {
                *time > playhead
            } else {
                *time < playhead
            }
        })
        .reduce(|a, b| if forward { a.min(b) } else { a.max(b) })
}

/// Reset chosen transform properties, including their animation, in one command.
pub(crate) fn reset_transform(clip: &Clip, opacity: bool) -> Command {
    let mut commands = Vec::new();
    for animation in &clip.animations {
        if matches!(&animation.target, Target::Transform(property) if (*property == TransformProperty::Opacity) == opacity)
        {
            for time in animation.keys.keys().keys() {
                commands.push(Command::RemoveKeyframe {
                    id: clip.id,
                    target: animation.target.clone(),
                    time: *time,
                });
            }
        }
    }
    let mut transform = if opacity {
        clip.transform
    } else {
        Transform {
            opacity: clip.transform.opacity,
            ..Transform::default()
        }
    };
    if opacity {
        transform.opacity = 1.;
    }
    commands.push(Command::SetTransform {
        id: clip.id,
        transform,
    });
    Command::Batch { commands }
}

#[cfg(test)]
mod viewer_inspector_tests {
    use super::*;
    use animathio_core::{ClipId, ClipKind, History, Project, TimeRange, Track, TrackId};

    #[test]
    fn property_navigation_skips_trimmed_keys_and_uses_project_ticks() {
        let mut project = Project::default();
        Command::AddTrack {
            track: Track::new(TrackId(1), "Visual"),
            index: 0,
        }
        .apply(&mut project)
        .unwrap();
        let clip = Clip::new(
            ClipId(1),
            ClipKind::Error("fixture".into()),
            TimeRange::new(Time(100), Time(300)).unwrap(),
        );
        Command::AddClip {
            track: TrackId(1),
            clip,
        }
        .apply(&mut project)
        .unwrap();
        let target = Target::Transform(TransformProperty::X);
        for local in [0, 80, 180, 240] {
            Command::AddKeyframe {
                id: ClipId(1),
                target: target.clone(),
                time: Time(local),
                keyframe: Keyframe {
                    value: 0.5.into(),
                    interpolation: Interpolation::Linear,
                },
            }
            .apply(&mut project)
            .unwrap();
        }
        let clip = project.tracks()[0].clips().values().next().unwrap();
        assert_eq!(
            adjacent_key(clip, &target, Time(180), false),
            Some(Time(100))
        );
        assert_eq!(
            adjacent_key(clip, &target, Time(180), true),
            Some(Time(280))
        );
        assert_eq!(adjacent_key(clip, &target, Time(280), true), None);
        assert_eq!(
            adjacent_key(
                clip,
                &Target::Transform(TransformProperty::Y),
                Time(180),
                true
            ),
            None
        );
    }

    #[test]
    fn adjacent_key_includes_keyframe_at_clip_end_and_skips_trimmed_tail() {
        let mut project = Project::default();
        Command::AddTrack {
            track: Track::new(TrackId(1), "Visual"),
            index: 0,
        }
        .apply(&mut project)
        .unwrap();
        let clip = Clip::new(
            ClipId(1),
            ClipKind::Error("fixture".into()),
            TimeRange::new(Time(100), Time(300)).unwrap(),
        );
        Command::AddClip {
            track: TrackId(1),
            clip,
        }
        .apply(&mut project)
        .unwrap();
        let target = Target::Transform(TransformProperty::Rotation);
        for (local, value) in [(0, 0.0), (200, std::f64::consts::TAU), (250, 1.0)] {
            Command::AddKeyframe {
                id: ClipId(1),
                target: target.clone(),
                time: Time(local),
                keyframe: Keyframe {
                    value: value.into(),
                    interpolation: Interpolation::Linear,
                },
            }
            .apply(&mut project)
            .unwrap();
        }
        let clip = project.tracks()[0].clips().values().next().unwrap();
        assert_eq!(
            adjacent_key(clip, &target, Time(100), true),
            Some(Time(300))
        );
        assert_eq!(adjacent_key(clip, &target, Time(300), true), None);
        assert_eq!(
            adjacent_key(clip, &target, Time(300), false),
            Some(Time(100))
        );
    }

    #[test]
    fn reset_is_one_undo_step_and_preserves_other_sections() {
        let mut project = Project::default();
        Command::AddTrack {
            track: Track::new(TrackId(1), "Visual"),
            index: 0,
        }
        .apply(&mut project)
        .unwrap();
        let mut clip = Clip::new(
            ClipId(1),
            ClipKind::Error("fixture".into()),
            TimeRange::new(Time(0), Time(1000)).unwrap(),
        );
        clip.transform.x = 0.8;
        clip.transform.opacity = 0.4;
        Command::AddClip {
            track: TrackId(1),
            clip,
        }
        .apply(&mut project)
        .unwrap();
        for property in [TransformProperty::X, TransformProperty::Opacity] {
            Command::AddKeyframe {
                id: ClipId(1),
                target: Target::Transform(property),
                time: Time(0),
                keyframe: Keyframe {
                    value: 0.3.into(),
                    interpolation: Interpolation::Hold,
                },
            }
            .apply(&mut project)
            .unwrap();
        }
        let original = project.clone();
        let clip = project.tracks()[0].clips().values().next().unwrap();
        let command = reset_transform(clip, false);
        let mut history = History::default();
        history.execute(&mut project, &command).unwrap();
        let clip = project.tracks()[0].clips().values().next().unwrap();
        assert_eq!(clip.transform.x, 0.5);
        assert_eq!(clip.transform.opacity, 0.4);
        assert_eq!(clip.animations.len(), 1);
        assert_eq!(
            clip.animations[0].target,
            Target::Transform(TransformProperty::Opacity)
        );
        history.undo(&mut project).unwrap();
        assert_eq!(project, original);
    }

    #[test]
    fn adjacent_clip_key_steps_across_all_targets() {
        let mut clip = Clip::new(
            ClipId(1),
            ClipKind::Error("fixture".into()),
            TimeRange::new(Time(1000), Time(5000)).unwrap(),
        );
        // Keyframes are only mutable inside core, so build the curves through serde.
        let animation = |target: Target, keys: &[(i64, f64)]| -> animathio_core::Animation {
            let keys: serde_json::Map<String, serde_json::Value> = keys
                .iter()
                .map(|(local, value)| {
                    let key = Keyframe {
                        value: ParamValue::Number(*value),
                        interpolation: Interpolation::Linear,
                    };
                    (local.to_string(), serde_json::to_value(key).unwrap())
                })
                .collect();
            serde_json::from_value(json!({ "target": target, "keys": keys })).unwrap()
        };
        // Outside keys before start / after end are ignored (4500 local = 5500 > end).
        clip.animations = vec![
            animation(
                Target::Transform(TransformProperty::X),
                &[(0, 0.2), (4500, 0.9)],
            ),
            animation(
                Target::Transform(TransformProperty::Rotation),
                &[(1500, 1.0)],
            ),
            animation(
                Target::Transform(TransformProperty::Opacity),
                &[(4000, 0.5)],
            ),
        ];
        assert_eq!(adjacent_clip_key(&clip, Time(500), true), Some(Time(1000)));
        assert_eq!(adjacent_clip_key(&clip, Time(1000), true), Some(Time(2500)));
        assert_eq!(adjacent_clip_key(&clip, Time(2500), true), Some(Time(5000)));
        assert_eq!(adjacent_clip_key(&clip, Time(5000), true), None);
        assert_eq!(
            adjacent_clip_key(&clip, Time(5000), false),
            Some(Time(2500))
        );
        assert_eq!(
            adjacent_clip_key(&clip, Time(2500), false),
            Some(Time(1000))
        );
        assert_eq!(adjacent_clip_key(&clip, Time(1000), false), None);
    }
}
