mod audio;
use super::{el, row, text, type_, El, ShellState, Synara};
use serde_json::json;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

static MIC: rune::Icon = rune::Icon {
    name: "mic",
    view: 24.,
    body: r#"<g stroke="currentColor" stroke-width="2" stroke-linecap="round" fill="none"><rect x="9" y="2" width="6" height="12" rx="3"/><path d="M5 10v1a7 7 0 0 0 14 0v-1M12 18v4"/></g>"#,
};

#[derive(Clone, PartialEq)]
struct Target {
    thread: Option<String>,
    project: Option<String>,
    selection: (String, String),
    account: String,
}

fn target(s: &ShellState) -> Option<(Target, bool)> {
    resolve_target(s, None)
}

fn resolve_target(s: &ShellState, active: Option<&str>) -> Option<(Target, bool)> {
    if s.surface != "chat"
        || s.interactions.visible(s)
        || crate::design_canvas::chrome::chat_active(s)
        || !crate::accounts::provider_enabled(s, "codex")
    {
        return None;
    }
    let selection = crate::selected_model_runtime_context(s)
        .map(|(p, i, _, _)| (p, i))
        .unwrap_or_default();
    let (account, available) = if let Some(id) = active {
        // A transient provider refresh must not tear down the recording or redirect it.
        s.provider_account_options
            .iter()
            .find(|a| a.enabled && a.provider == "codex" && a.instance_id == id)?;
        let ready = s.provider_rows.iter().any(|p| {
            p.provider == "codex"
                && p.instance_id == id
                && p.available
                && p.auth_status != "unauthenticated"
                && p.voice_available
        });
        (id.to_owned(), ready)
    } else {
        let row = s
            .provider_rows
            .iter()
            .filter(|p| p.provider == "codex" && p.available && p.auth_status != "unauthenticated")
            .filter_map(|p| {
                let account = s.provider_account_options.iter().find(|a| {
                    a.provider == "codex" && a.enabled && a.instance_id == p.instance_id
                })?;
                let selected = selection.0 == "codex" && selection.1 == p.instance_id;
                Some((
                    (
                        !p.voice_available,
                        !selected,
                        !account.is_default,
                        &p.instance_id,
                    ),
                    p,
                ))
            })
            .min_by_key(|(priority, _)| *priority)?
            .1;
        (row.instance_id.clone(), row.voice_available)
    };
    let project = match s.selected_thread.as_ref() {
        Some(id) => s
            .threads
            .iter()
            .find(|t| t.id == *id)
            .map(|t| t.project_id.clone()),
        None => s.draft_project().map(|p| p.id.clone()),
    };
    Some((
        Target {
            thread: s.selected_thread.clone(),
            project,
            selection,
            account,
        },
        available,
    ))
}

enum Event {
    Started,
    Level(f32),
    Done(Result<String, String>),
}

enum Phase {
    Starting,
    Waiting(Instant),
    Recording(Instant),
    Transcribing { send: bool },
}

pub(crate) struct Session {
    target: Target,
    phase: Phase,
    levels: [f32; 16],
    control: Sender<()>,
    events: Receiver<Event>,
}

fn notify(s: &mut ShellState, message: &str) {
    s.toasts.push(crate::state::ToastRow {
        id: s.toasts.len() as u64 + 1,
        title: "Voice note".into(),
        body: message
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(250)
            .collect(),
        ..Default::default()
    });
}

fn run(target: Target, control: Receiver<()>, events: &Sender<Event>) -> Result<String, String> {
    let client = crate::commands::shared_client().ok_or("Connection unavailable.")?;
    let samples = audio::record(&control, events)?;
    let mut transcript = Vec::new();
    for samples in samples.chunks(audio::CLIP) {
        if control.try_recv() != Err(TryRecvError::Empty) {
            return Err("Cancelled".into());
        }
        let mut payload = audio::clip(samples)?;
        payload["providerInstanceId"] = json!(target.account);
        payload["threadId"] = json!(target.thread);
        let result = client
            .call_cancellable("server.transcribeVoice", payload, &control)?
            .ok_or("Voice transcription is unavailable.")?;
        let text = result["text"]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or("No speech detected.")?;
        transcript.push(text.to_owned());
    }
    Ok(transcript.join(" "))
}

fn start(s: &mut ShellState, tx: &mut rune::Tx) {
    if s.voice.is_some() {
        return;
    }
    let Some((target, capable)) = target(s) else {
        return;
    };
    if !capable {
        return notify(
            s,
            "Voice transcription requires a ChatGPT sign-in through Codex.",
        );
    }
    let (control, commands) = channel();
    let (updates, events) = channel();
    s.voice = Some(Session {
        target: target.clone(),
        phase: Phase::Starting,
        levels: [0.; 16],
        control,
        events,
    });
    tx.focus("prompt", false);
    std::thread::spawn(move || {
        let result = run(target, commands, &updates);
        let _ = updates.send(Event::Done(result));
    });
}

pub(super) fn stop(s: &mut ShellState, send: bool) {
    if let Some(session) = s.voice.as_mut() {
        if matches!(session.phase, Phase::Waiting(at) | Phase::Recording(at) if at.elapsed() >= Duration::from_millis(250))
        {
            session.phase = Phase::Transcribing { send };
            let _ = session.control.send(());
        }
    }
}

pub(crate) fn key(s: &mut ShellState, ev: &rune::KeyEvent) -> bool {
    if s.voice.is_none() {
        return false;
    }
    match ev.key {
        rune::Key::Escape => s.voice = None,
        rune::Key::Enter if !ev.mods.shift => stop(s, s.general.voice_enter == "send"),
        _ => return false,
    }
    true
}

fn append(before: &str, transcript: &str) -> Option<String> {
    let transcript = transcript.trim();
    if transcript.is_empty() {
        return None;
    }
    let before = before.trim_end();
    Some(if before.is_empty() {
        transcript.to_owned()
    } else {
        format!("{before}\n{transcript}")
    })
}

pub(crate) fn poll(s: &mut ShellState, tx: &mut rune::Tx) -> bool {
    let Some(current) = s.voice.as_ref() else {
        return false;
    };
    let active = resolve_target(s, Some(&current.target.account));
    if !matches!(&active,Some((t,_)) if t==&current.target) {
        s.voice = None;
        return true;
    }
    let mut changed = false;
    while let Some(session) = s.voice.as_mut() {
        match session.events.try_recv() {
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                s.voice = None;
                notify(s, "Voice capture stopped unexpectedly.");
                return true;
            }
            Ok(Event::Started) => {
                session.phase = Phase::Waiting(Instant::now());
                let account = session.target.account.clone();
                std::thread::spawn(move || {
                    if let Some(client) = crate::commands::shared_client() {
                        client.call(
                            "server.prewarmVoice",
                            json!({"provider":"codex","providerInstanceId":account}),
                        );
                    }
                });
            }
            Ok(Event::Level(peak)) => {
                if matches!(session.phase, Phase::Waiting(_)) {
                    session.phase = Phase::Recording(Instant::now());
                }
                session.levels.rotate_left(1);
                session.levels[15] = peak.clamp(0., 1.);
            }
            Ok(Event::Done(result)) => {
                let send = matches!(session.phase, Phase::Transcribing { send: true });
                s.voice = None;
                if !matches!(active, Some((_, true))) {
                    notify(s, "Voice transcription is unavailable for this account.");
                    return true;
                }
                match result {
                    Ok(transcript) => {
                        if let Some(next) = append(&s.prompt.text, &transcript) {
                            s.prompt = rune::TextEdit::default();
                            s.prompt.insert(&next);
                            tx.focus("prompt", false);
                            if send {
                                super::send_draft(s, false);
                            }
                        }
                    }
                    Err(e) => notify(s, &e),
                }
            }
        }
        changed = true;
    }
    changed
}

fn button(label: &'static str, icon: &'static rune::Icon, t: &Synara) -> El {
    el().key(label)
        .size(28., 28.)
        .center()
        .radius(14.)
        .role("button")
        .label(label)
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .hover_fill(t.chip_fill)
        .child(rune::icon(icon, 16.).color(t.muted_foreground))
}

pub(super) fn controls(s: &ShellState, t: &Synara) -> El {
    use crate::central_icons::{CI_CIRCLE_X, CI_STOP_FILLED};
    let mut group = row().key("voice-controls").gap(5.).items_center();
    let Some(session) = s.voice.as_ref() else {
        if target(s).is_none() {
            return super::send_button(s, t);
        }
        return group
            .child(button("Record voice note", &MIC, t).on_press_tx(start))
            .child(super::send_button(s, t))
            .into();
    };
    let label = match session.phase {
        Phase::Starting => "Starting microphone…".into(),
        Phase::Waiting(_) => "Waiting for audio…".into(),
        Phase::Transcribing { .. } => "Transcribing voice".into(),
        Phase::Recording(started) => {
            let secs = started.elapsed().as_secs();
            for level in session.levels {
                group = group.child(
                    el().w(2.)
                        .h(2. + level.sqrt() * 18.)
                        .radius(1.)
                        .fill(t.muted_foreground),
                );
            }
            format!("{}:{:02}", secs / 60, secs % 60)
        }
    };
    group = group
        .child(text(label).font(type_::body()).color(t.muted_foreground))
        .child(
            button("Cancel voice recording", &CI_CIRCLE_X, t)
                .on_press(|s: &mut ShellState| s.voice = None),
        );
    if matches!(session.phase, Phase::Recording(_) | Phase::Waiting(_)) {
        group = group.child(
            button("Stop voice note", &CI_STOP_FILLED, t)
                .on_press(|s: &mut ShellState| stop(s, false)),
        );
    }
    group.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::apply_provider_rows_snapshot;

    fn recording() -> (ShellState, Sender<Event>, Receiver<()>) {
        let mut s = ShellState::default();
        s.surface = "chat".into();
        s.selected_thread = Some("first".into());
        s.prompt.insert("Draft");
        s.provider_account_options = crate::derive_provider_account_options(
            &json!({"providers":{"codex":{"accounts":[{"id":"work","name":"Work"}]}}}),
            &[],
        );
        apply_provider_rows_snapshot(
            &mut s,
            &json!({"providers":[
                {"provider":"codex","available":true,"voiceTranscriptionAvailable":false},
                {"provider":"codex","instanceId":"codex_work","available":true,"voiceTranscriptionAvailable":true}
            ]}),
        );
        let (target, capable) = target(&s).unwrap();
        assert!(capable);
        assert_eq!(target.account, "codex_work");
        let (control, commands) = channel();
        let (updates, events) = channel();
        s.voice = Some(Session {
            target,
            phase: Phase::Recording(Instant::now() - Duration::from_secs(1)),
            levels: [0.; 16],
            control,
            events,
        });
        (s, updates, commands)
    }

    fn press(s: &mut ShellState, key_code: rune::Key) {
        assert!(key(
            s,
            &rune::KeyEvent {
                key: key_code,
                mods: Default::default()
            }
        ));
    }

    #[test]
    fn enter_transcribes_once_and_escape_drops_a_pending_send() {
        let (mut s, updates, commands) = recording();
        s.general.voice_enter = "stop";
        press(&mut s, rune::Key::Enter);
        press(&mut s, rune::Key::Enter);
        assert_eq!(commands.try_recv(), Ok(()));
        assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
        updates.send(Event::Done(Ok("A note".into()))).unwrap();
        poll(&mut s, &mut rune::Tx::default());
        assert_eq!(s.prompt.text, "Draft\nA note");
        assert!(s.voice.is_none());

        let (mut s, updates, commands) = recording();
        s.general.voice_enter = "send";
        press(&mut s, rune::Key::Enter);
        assert!(matches!(
            s.voice.as_ref().unwrap().phase,
            Phase::Transcribing { send: true }
        ));
        assert_eq!(commands.try_recv(), Ok(()));
        press(&mut s, rune::Key::Escape);
        assert_eq!(commands.try_recv(), Err(TryRecvError::Disconnected));
        assert!(updates.send(Event::Done(Ok("Late".into()))).is_err());
        assert_eq!(s.prompt.text, "Draft");
    }

    #[test]
    fn temporary_provider_loss_keeps_cancel_and_the_original_target() {
        let (mut s, updates, _commands) = recording();
        s.onboarding_step = -1;
        s.tour_step = -1;
        stop(&mut s, false);
        s.provider_rows[1].available = false;
        poll(&mut s, &mut rune::Tx::default());
        assert_eq!(s.voice.as_ref().unwrap().target.account, "codex_work");
        let mut rt = rune::Runtime::new(s, crate::view, (1200., 800.), rune::Env::new(true, 1.));
        rt.frame(0.);
        rt.frame(0.016);
        let (x, y) = rt
            .find("Cancel voice recording")
            .expect("visible cancel button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.032);
        assert!(rt.state.voice.is_none());
        assert!(updates.send(Event::Done(Ok("Late".into()))).is_err());
        assert_eq!(rt.state.prompt.text, "Draft");
    }

    #[test]
    fn changing_account_or_thread_discards_the_old_transcript() {
        for switch_account in [false, true] {
            let (mut s, updates, _commands) = recording();
            stop(&mut s, true);
            updates.send(Event::Done(Ok("Late".into()))).unwrap();
            if switch_account {
                s.provider_rows[1].available = false;
            } else {
                s.selected_thread = Some("second".into());
            }
            poll(&mut s, &mut rune::Tx::default());
            assert!(s.voice.is_none());
            assert_eq!(s.prompt.text, "Draft");
        }
    }
    #[test]
    fn preserve_indentation_and_discard_blank_transcriptions() {
        assert_eq!(
            append("  draft   ", "  second line  ").as_deref(),
            Some("  draft\nsecond line")
        );
        assert_eq!(append("  ", " note ").as_deref(), Some("note"));
        assert!(append("text", " \n").is_none());
    }
}
