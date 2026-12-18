//! Пауза VK по структурированным событиям ядра, а не по тексту журнала.
use crate::player::{Player, TalkPause};
use serde_json::Value;
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct DialogPause {
    dialog: Option<Dialog>,
}

struct Dialog {
    profile: String,
    engine: String,
    started_at: Option<i64>,
    ticket: Option<TalkPause>,
}

impl DialogPause {
    pub(crate) fn on_event(&mut self, event: &Value, enabled: bool, player: &Arc<Player>) {
        if event["type"] == "dialog.listening" {
            player.set_dialog_active(true);
        }
        self.handle(
            event,
            enabled,
            || player.pause_for_talk(),
            |ticket| match player.resume_after_talk(ticket) {
                Ok(true) => eprintln!("vkpymusic: автостарт: dialog.ended; поколение={}", ticket.generation),
                Ok(false) => {}
                Err(e) => eprintln!("vkpymusic: автостарт после dialog.ended не удался: {e}"),
            },
        );
        player.set_dialog_active(self.dialog.is_some());
    }

    fn handle(
        &mut self,
        event: &Value,
        enabled: bool,
        pause: impl FnOnce() -> Option<TalkPause>,
        resume: impl FnOnce(TalkPause),
    ) {
        let profile = event["profile"].as_str().unwrap_or("");
        let engine = event["engine"].as_str().unwrap_or("");
        let ts = event["ts"].as_i64();
        let same_scope = |d: &Dialog| d.profile == profile && d.engine == engine;
        let older = |d: &Dialog| matches!((ts, d.started_at), (Some(ts), Some(start)) if ts < start);

        match event["type"].as_str() {
            Some("dialog.listening") => {
                // На одной сессии ядро повторяет listening после реплики и при перебивании.
                // Не переоткрываем автоматическую паузу после ручного Play/Pause.
                let continuation = matches!(
                    event["source"].as_str(),
                    None | Some("ready" | "after_reply" | "interrupt" | "resume")
                );
                if self.dialog.as_ref().is_some_and(|d| older(d) || (same_scope(d) && continuation)) {
                    return;
                }
                let previous_ticket = self.dialog.take().and_then(|d| d.ticket);
                let ticket = if enabled { pause() } else { previous_ticket };
                if ticket.is_some() && ticket != previous_ticket {
                    let t = ticket.unwrap();
                    eprintln!("vkpymusic: автопауза: dialog.listening; прежний pid={}; поколение={}", t.pid, t.generation);
                }
                self.dialog = Some(Dialog {
                    profile: profile.to_owned(),
                    engine: engine.to_owned(),
                    started_at: ts,
                    ticket,
                });
            }
            Some("dialog.ended") => {
                if self.dialog.as_ref().is_some_and(|d| same_scope(d) && !older(d))
                    && let Some(ticket) = self.dialog.take().and_then(|d| d.ticket)
                {
                    resume(ticket);
                }
            }
            // speaking_end бывает между репликами, пока сессия всё ещё активна.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    fn event(kind: &str, profile: &str, ts: i64, source: &str) -> Value {
        json!({"type":kind, "profile":profile, "engine":"gpt", "ts":ts, "source":source})
    }

    #[test]
    fn only_a_matching_dialog_end_resumes_and_only_once() {
        let mut controller = DialogPause::default();
        let starts = Cell::new(0);
        let ends = Cell::new(0);
        let mut dispatch = |kind, profile, ts, source| controller.handle(
            &event(kind, profile, ts, source),
            true,
            || { starts.set(starts.get() + 1); Some(TalkPause::fixture()) },
            |t| { assert_eq!(t, TalkPause::fixture()); ends.set(ends.get() + 1); },
        );
        dispatch("dialog.listening", "p1", 10, "двойное касание");
        dispatch("dialog.speaking_end", "p1", 11, "");
        dispatch("dialog.listening", "p1", 12, "after_reply");
        dispatch("dialog.ended", "p2", 13, "");
        dispatch("dialog.ended", "p1", 9, "");
        assert_eq!((starts.get(), ends.get()), (1, 0));
        dispatch("dialog.ended", "p1", 14, "");
        dispatch("dialog.ended", "p1", 15, "");
        assert_eq!((starts.get(), ends.get()), (1, 1));
    }

    #[test]
    fn manual_pause_is_not_owned_by_the_dialog() {
        let mut c = DialogPause::default();
        c.handle(&event("dialog.listening","p1",10,"кнопка"), true, || None, |_| panic!());
        c.handle(&event("dialog.listening","p1",11,"after_reply"), true, || panic!(), |_| panic!());
        c.handle(&event("dialog.ended","p1",12,""), true, || panic!(), |_| panic!());
        assert!(c.dialog.is_none());
    }

    #[test]
    fn disabling_autopause_mid_dialog_does_not_resume_early() {
        let mut c = DialogPause::default();
        c.handle(&event("dialog.listening","p1",10,"кнопка"), true, || Some(TalkPause::fixture()), |_| panic!());
        c.handle(&event("dialog.speaking_end","p1",11,""), false, || panic!(), |_| panic!());
        let resumed = Cell::new(false);
        c.handle(&event("dialog.ended","p1",12,""), false, || panic!(), |_| resumed.set(true));
        assert!(resumed.get());
        c.handle(&event("dialog.listening","p1",13,"кнопка"), false, || panic!(), |_| panic!());
        c.handle(&event("dialog.ended","p1",14,""), false, || panic!(), |_| panic!());
    }
}
