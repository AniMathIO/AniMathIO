//! Effect parameter ranges. Core only knows names and finiteness, so range checks live
//! where the plugin descriptors are: command producers call [`validate_effect_command`]
//! before applying a command, and the renderer clamps whatever is stored.

use crate::effects::{EffectDescriptor, EffectParam};
use animathio_core::{AudioChain, ClipId, Command, EffectId, ParamValue, Project, Target};
use std::collections::BTreeMap;

impl EffectParam {
    /// `value` limited to this parameter's declared range.
    #[must_use]
    pub fn clamp(&self, value: f64) -> f64 {
        value.clamp(self.min, self.max)
    }

    fn check(&self, effect: &str, value: f64) -> Result<(), String> {
        if (self.min..=self.max).contains(&value) {
            Ok(())
        } else {
            Err(format!(
                "effect {effect} parameter {:?} = {value} is outside its range {}..={}",
                self.id, self.min, self.max
            ))
        }
    }
}

impl EffectDescriptor {
    /// The declared parameter called `name`.
    #[must_use]
    pub fn param(&self, name: &str) -> Option<&EffectParam> {
        self.params.iter().find(|param| param.id == name)
    }

    fn check_param(&self, name: &str, value: f64) -> Result<(), String> {
        self.param(name)
            .ok_or_else(|| format!("effect {} has no parameter {name:?}", self.effect_id))?
            .check(&self.effect_id, value)
    }

    /// [`Self::check_param`] for an audio filter, with the wording `add_audio_effect` uses.
    fn check_audio_param(&self, name: &str, value: f64) -> Result<(), String> {
        let param = self
            .param(name)
            .ok_or_else(|| format!("audio effect {} has no parameter {name:?}", self.effect_id))?;
        if (param.min..=param.max).contains(&value) {
            Ok(())
        } else {
            Err(format!(
                "audio effect {} parameter {name:?} must be within {}..={}",
                self.effect_id, param.min, param.max
            ))
        }
    }

    /// Reject any parameter that is unknown or outside its declared range.
    pub fn validate_params(&self, params: &BTreeMap<String, f64>) -> Result<(), String> {
        params
            .iter()
            .try_for_each(|(name, value)| self.check_param(name, *value))
    }

    /// `params` with every declared parameter clamped into its range. Names the effect
    /// does not declare are passed through untouched.
    #[must_use]
    pub fn clamped_params(&self, params: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
        params
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    self.param(name).map_or(*value, |param| param.clamp(*value)),
                )
            })
            .collect()
    }
}

/// Check the effect parameters a user-facing command would store (new effect
/// instances, `SetEffectParam`, effect keyframes, `SetAudioEffectParam`) against the
/// plugin descriptors: `descriptors` lists the pixel effects, `audio_descriptors` the
/// audio filters.
///
/// Effects whose plugin is not loaded cannot be checked and pass. `Exact` commands (undo
/// and redo) pass so a stored out-of-range value never blocks history. Call it before
/// applying commands from the editor, the control socket and MCP.
pub fn validate_effect_command(
    project: &Project,
    command: &Command,
    descriptors: &dyn Fn() -> Vec<EffectDescriptor>,
    audio_descriptors: &dyn Fn() -> Vec<EffectDescriptor>,
) -> Result<(), String> {
    if !mentions_effect_params(command) {
        return Ok(());
    }
    let catalog = Catalog {
        video: descriptors(),
        audio: if mentions_audio_effect_params(command) {
            audio_descriptors()
        } else {
            Vec::new()
        },
    };
    let mut added = Added::default();
    validate(project, command, &catalog, &mut added)
}

/// Whether `command` stores effect parameters, i.e. whether
/// [`validate_effect_command`] needs the plugin descriptors at all.
#[must_use]
pub fn mentions_effect_params(command: &Command) -> bool {
    match command {
        Command::AddEffect { .. } | Command::SetEffectParam { .. } => true,
        Command::AddKeyframe { target, .. } => matches!(target, Target::Effect { .. }),
        Command::SetAudioEffectParam { value, .. } => value.is_some(),
        Command::Batch { commands } => commands.iter().any(mentions_effect_params),
        _ => false,
    }
}

fn mentions_audio_effect_params(command: &Command) -> bool {
    match command {
        Command::SetAudioEffectParam { value, .. } => value.is_some(),
        Command::Batch { commands } => commands.iter().any(mentions_audio_effect_params),
        _ => false,
    }
}

struct Catalog {
    video: Vec<EffectDescriptor>,
    audio: Vec<EffectDescriptor>,
}

fn find<'a>(
    descriptors: &'a [EffectDescriptor],
    plugin: &str,
    effect: &str,
) -> Option<&'a EffectDescriptor> {
    descriptors
        .iter()
        .find(|d| d.plugin_id == plugin && d.effect_id == effect)
}

/// Effects added earlier in the same batch, as (plugin, effect) ids.
#[derive(Default)]
struct Added {
    video: BTreeMap<(ClipId, EffectId), (String, String)>,
    audio: BTreeMap<(AudioChain, EffectId), (String, String)>,
}

/// The (plugin, effect) ids of audio effect `effect` in `chain`.
fn audio_identity(
    project: &Project,
    chain: AudioChain,
    effect: EffectId,
    added: &Added,
) -> Option<(String, String)> {
    if let Some(identity) = added.audio.get(&(chain, effect)) {
        return Some(identity.clone());
    }
    let instances: &[animathio_core::EffectInstance] = match chain {
        AudioChain::Clip(clip) => {
            &project
                .tracks()
                .iter()
                .find_map(|track| track.clips().get(&clip))?
                .audio_effects
        }
        AudioChain::Track(track) => project
            .tracks()
            .iter()
            .find(|candidate| candidate.id() == track)?
            .audio_effects(),
    };
    instances
        .iter()
        .find(|instance| instance.id == effect)
        .map(|instance| (instance.plugin.clone(), instance.effect.clone()))
}

fn validate(
    project: &Project,
    command: &Command,
    catalog: &Catalog,
    added: &mut Added,
) -> Result<(), String> {
    let find_video = |plugin: &str, effect: &str| find(&catalog.video, plugin, effect);
    let identity = |clip: ClipId, effect: EffectId, added: &Added| {
        added.video.get(&(clip, effect)).cloned().or_else(|| {
            project
                .tracks()
                .iter()
                .find_map(|track| track.clips().get(&clip))?
                .effects
                .iter()
                .find(|instance| instance.id == effect)
                .map(|instance| (instance.plugin.clone(), instance.effect.clone()))
        })
    };
    match command {
        Command::Batch { commands } => {
            for command in commands {
                validate(project, command, catalog, added)?;
            }
        }
        Command::AddAudioEffect { chain, effect, .. } => {
            added.audio.insert(
                (*chain, effect.id),
                (effect.plugin.clone(), effect.effect.clone()),
            );
        }
        Command::SetAudioEffectParam {
            chain,
            effect,
            name,
            value: Some(value),
        } => {
            if let Some((plugin, filter)) = audio_identity(project, *chain, *effect, added)
                && let Some(descriptor) = find(&catalog.audio, &plugin, &filter)
            {
                descriptor.check_audio_param(name, *value)?;
            }
        }
        Command::AddEffect { id, effect, .. } => {
            added.video.insert(
                (*id, effect.id),
                (effect.plugin.clone(), effect.effect.clone()),
            );
            if let Some(descriptor) = find_video(&effect.plugin, &effect.effect) {
                descriptor.validate_params(&effect.params)?;
            }
        }
        Command::SetEffectParam {
            id,
            effect,
            name,
            value: Some(value),
        } => {
            if let Some((plugin, filter)) = identity(*id, *effect, added)
                && let Some(descriptor) = find_video(&plugin, &filter)
            {
                descriptor.check_param(name, *value)?;
            }
        }
        Command::AddKeyframe {
            id,
            target: Target::Effect { effect, param },
            keyframe,
            ..
        } => {
            if let Some((plugin, filter)) = identity(*id, *effect, added)
                && let Some(descriptor) = find_video(&plugin, &filter)
            {
                match &keyframe.value {
                    ParamValue::Number(value) => descriptor.check_param(param, *value)?,
                    _ => {
                        return Err(format!(
                            "effect parameter {param:?} keyframes must be numbers"
                        ));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use animathio_core::{EffectInstance, Track, TrackId};

    fn gain() -> EffectDescriptor {
        EffectDescriptor {
            plugin_id: "test.audio".into(),
            effect_id: "gain".into(),
            name: "Gain".into(),
            description: String::new(),
            params: vec![EffectParam {
                id: "gain_db".into(),
                label: "Gain (dB)".into(),
                min: -60.0,
                max: 24.0,
                default: 0.0,
                step: 0.1,
            }],
        }
    }

    fn add(id: u64) -> Command {
        Command::AddAudioEffect {
            chain: AudioChain::Track(TrackId(1)),
            index: 0,
            effect: EffectInstance::new(
                EffectId(id),
                "test.audio",
                "gain",
                BTreeMap::from([("gain_db".to_owned(), 0.0)]),
            ),
        }
    }

    fn set(id: u64, name: &str, value: f64) -> Command {
        Command::SetAudioEffectParam {
            chain: AudioChain::Track(TrackId(1)),
            effect: EffectId(id),
            name: name.into(),
            value: Some(value),
        }
    }

    #[test]
    fn audio_effect_params_are_checked_against_the_audio_descriptors() {
        let mut project = Project::default();
        Command::AddTrack {
            track: Track::new(TrackId(1), "t"),
            index: 0,
        }
        .apply(&mut project)
        .unwrap();
        add(1).apply(&mut project).unwrap();
        let check = |command: &Command| {
            validate_effect_command(&project, command, &Vec::<EffectDescriptor>::new, &|| {
                vec![gain()]
            })
        };
        assert!(mentions_effect_params(&set(1, "gain_db", 3.0)));
        assert_eq!(check(&set(1, "gain_db", 3.0)), Ok(()));
        assert_eq!(
            check(&set(1, "gain_db", 1e9)),
            Err("audio effect gain parameter \"gain_db\" must be within -60..=24".to_owned())
        );
        assert_eq!(
            check(&set(1, "typo", 3.0)),
            Err("audio effect gain has no parameter \"typo\"".to_owned())
        );
        // Inside a batch, including an effect the same batch adds.
        assert!(
            check(&Command::Batch {
                commands: vec![add(2), set(2, "gain_db", 99.0)],
            })
            .is_err()
        );
        // Removing a value, unknown effects and undo/redo are not checked.
        let remove = Command::SetAudioEffectParam {
            chain: AudioChain::Track(TrackId(1)),
            effect: EffectId(1),
            name: "typo".into(),
            value: None,
        };
        assert!(!mentions_effect_params(&remove));
        assert_eq!(check(&set(7, "gain_db", 1e9)), Ok(()));
        assert_eq!(
            check(&Command::Exact {
                command: Box::new(set(1, "gain_db", 1e9)),
            }),
            Ok(())
        );
        // Without the audio plugin loaded nothing can be checked.
        assert_eq!(
            validate_effect_command(
                &project,
                &set(1, "gain_db", 1e9),
                &Vec::<EffectDescriptor>::new,
                &Vec::<EffectDescriptor>::new
            ),
            Ok(())
        );
    }
}
