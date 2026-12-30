//! Russian and English texts the shell shows itself (tray menu and tooltip). The web UI has its own strings
//! in `ui/src/i18n/`. Texts follow docs/05 sections 2 and 7.

use audio_pipeline::ipc::{Language, Phase, TrayState, WarningCode};

use crate::tray_state::{TrayProblem, TrayView};
use crate::util::format_hms;

/// Resolved language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    /// Russian.
    Ru,
    /// English.
    En,
}

/// `Auto` follows the Windows display language (Russian or English).
pub fn resolve(language: Language) -> Lang {
    match language {
        Language::Ru => Lang::Ru,
        Language::En => Lang::En,
        Language::Auto => {
            if crate::os::os_prefers_russian() {
                Lang::Ru
            } else {
                Lang::En
            }
        }
    }
}

/// Tray menu labels.
pub struct MenuTexts {
    /// Opens the main window on the record tab (consent is confirmed there).
    pub start: &'static str,
    /// Show the main window.
    pub open: &'static str,
    /// History tab.
    pub history: &'static str,
    /// Settings tab.
    pub settings: &'static str,
    /// Quit.
    pub quit: &'static str,
    /// Pause.
    pub pause: &'static str,
    /// Resume.
    pub resume: &'static str,
    /// Bookmark.
    pub bookmark: &'static str,
    /// Stop.
    pub stop: &'static str,
    /// Retry uploads now.
    pub retry: &'static str,
    /// Quit while uploading: the confirmation item.
    pub quit_confirm: &'static str,
    /// Restart to finish a waiting Store update (D145).
    pub restart_update: &'static str,
}

const MENU_RU: MenuTexts = MenuTexts {
    start: "Начать запись…",
    open: "Открыть",
    history: "История",
    settings: "Настройки",
    quit: "Выход",
    pause: "Пауза",
    resume: "Продолжить",
    bookmark: "Закладка",
    stop: "Стоп",
    retry: "Повторить сейчас",
    quit_confirm: "Выйти и прервать отправку",
    restart_update: "Перезапустить для обновления",
};

const MENU_EN: MenuTexts = MenuTexts {
    start: "Start recording…",
    open: "Open",
    history: "History",
    settings: "Settings",
    quit: "Quit",
    pause: "Pause",
    resume: "Resume",
    bookmark: "Bookmark",
    stop: "Stop",
    retry: "Retry now",
    quit_confirm: "Quit and interrupt the upload",
    restart_update: "Restart to update",
};

/// Menu labels in a language.
pub fn menu(lang: Lang) -> &'static MenuTexts {
    match lang {
        Lang::Ru => &MENU_RU,
        Lang::En => &MENU_EN,
    }
}

/// The restart question for a waiting Store update (D145).
pub struct UpdatePromptTexts {
    /// Window title.
    pub title: &'static str,
    /// The main line.
    pub instruction: &'static str,
    /// The explanation.
    pub content: &'static str,
    /// First button.
    pub restart: &'static str,
    /// Second button.
    pub later: &'static str,
    /// The whole text of the Yes / No box used when the two-button box is unavailable.
    pub fallback: &'static str,
}

const UPDATE_RU: UpdatePromptTexts = UpdatePromptTexts {
    title: "IronMemo Recorder",
    instruction: "Обновление готово к установке",
    content: "Чтобы установить его, IronMemo закроется и сразу запустится снова. Если программа не запустится сама, откройте \
              её из меню «Пуск».",
    restart: "Перезапустить",
    later: "Позже",
    fallback: "Обновление IronMemo готово к установке. Чтобы установить его, программа закроется и сразу запустится снова.\n\n\
               Перезапустить сейчас? «Нет» — напомнить позже.",
};

const UPDATE_EN: UpdatePromptTexts = UpdatePromptTexts {
    title: "IronMemo Recorder",
    instruction: "An update is ready to install",
    content: "To install it, IronMemo will close and start again right away. If it does not start by itself, open it from \
              the Start menu.",
    restart: "Restart",
    later: "Later",
    fallback: "An IronMemo update is ready to install. To install it, the app will close and start again right away.\n\n\
               Restart now? \u{201c}No\u{201d} reminds you later.",
};

/// The restart question in a language.
pub fn update_prompt(lang: Lang) -> &'static UpdatePromptTexts {
    match lang {
        Lang::Ru => &UPDATE_RU,
        Lang::En => &UPDATE_EN,
    }
}

/// Windows truncates tray tooltips at 127 UTF-16 units.
pub const TOOLTIP_MAX_CHARS: usize = 120;
/// Source labels in tooltips are shortened to this many characters.
const SOURCE_MAX_CHARS: usize = 40;

fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
        cut.push('…');
        cut
    }
}

/// Russian noun form for a count: 1 запись, 2 записи, 5 записей.
pub fn ru_plural(n: usize, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
    let (n10, n100) = (n % 10, n % 100);
    if n10 == 1 && n100 != 11 {
        one
    } else if (2..=4).contains(&n10) && !(12..=14).contains(&n100) {
        few
    } else {
        many
    }
}

/// Short problem text for the tooltip (docs/05 section 7).
pub fn problem_text(lang: Lang, problem: TrayProblem, source: &str) -> String {
    let code = match problem {
        TrayProblem::UploadFailed => WarningCode::UploadFailed,
        TrayProblem::Warning(code) => code,
    };
    match (lang, code) {
        (Lang::Ru, WarningCode::SilenceFromSource | WarningCode::SourceSilentWhilePlaying) => format!("Нет звука от {source}"),
        (Lang::En, WarningCode::SilenceFromSource | WarningCode::SourceSilentWhilePlaying) => format!("No sound from {source}"),
        (Lang::Ru, WarningCode::SourceExited) => format!("{source} закрыт"),
        (Lang::En, WarningCode::SourceExited) => format!("{source} was closed"),
        (Lang::Ru, WarningCode::MicrophoneLost) => "Микрофон отключён".to_string(),
        (Lang::En, WarningCode::MicrophoneLost) => "Microphone disconnected".to_string(),
        (Lang::Ru, WarningCode::ExclusiveMode) => "Устройство занято другим приложением".to_string(),
        (Lang::En, WarningCode::ExclusiveMode) => "Audio device is in exclusive use".to_string(),
        (Lang::Ru, WarningCode::LowDisk) => "Мало места на диске".to_string(),
        (Lang::En, WarningCode::LowDisk) => "Low disk space".to_string(),
        (Lang::Ru, WarningCode::UploadFailed) => "Не удалось отправить запись".to_string(),
        (Lang::En, WarningCode::UploadFailed) => "Upload failed".to_string(),
        (Lang::Ru, _) => "Требуется внимание".to_string(),
        (Lang::En, _) => "Needs attention".to_string(),
    }
}

/// Tooltip for the current tray view (docs/05 section 2).
pub fn tooltip(lang: Lang, view: &TrayView) -> String {
    let source = shorten(view.source_label.as_deref().unwrap_or("IronMemo"), SOURCE_MAX_CHARS);
    let time = format_hms(view.elapsed_ms);
    let text = match (view.state, lang) {
        (TrayState::Idle, Lang::Ru) => "IronMemo — готов к записи".to_string(),
        (TrayState::Idle, Lang::En) => "IronMemo — ready to record".to_string(),
        (TrayState::Recording, Lang::Ru) if view.phase == Phase::Starting => format!("Запуск записи · {source}"),
        (TrayState::Recording, Lang::En) if view.phase == Phase::Starting => format!("Starting · {source}"),
        (TrayState::Recording, Lang::Ru) => format!("Идёт запись · {source} · {time}"),
        (TrayState::Recording, Lang::En) => format!("Recording · {source} · {time}"),
        (TrayState::Paused, Lang::Ru) => format!("Пауза · {time}"),
        (TrayState::Paused, Lang::En) => format!("Paused · {time}"),
        (TrayState::Uploading, Lang::Ru) => format!("Отправка {} %", view.upload_percent.unwrap_or(0)),
        (TrayState::Uploading, Lang::En) => format!("Uploading {}%", view.upload_percent.unwrap_or(0)),
        (TrayState::Offline, Lang::Ru) => {
            format!("Нет сети · {} {} в очереди", view.queued, ru_plural(view.queued, "запись", "записи", "записей"))
        }
        (TrayState::Offline, Lang::En) => {
            let noun = if view.queued == 1 { "recording" } else { "recordings" };
            format!("Offline · {} {noun} queued", view.queued)
        }
        (TrayState::Error, _) => {
            let problem = view.problem.unwrap_or(TrayProblem::UploadFailed);
            let text = problem_text(lang, problem, &source);
            if view.phase == Phase::Idle {
                text
            } else {
                format!("{text} · {time}")
            }
        }
    };
    shorten(&text, TOOLTIP_MAX_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(state: TrayState, phase: Phase) -> TrayView {
        TrayView {
            state,
            phase,
            elapsed_ms: 754_000,
            source_label: Some("Zoom".into()),
            source_kind: None,
            upload_percent: Some(42),
            queued: 2,
            problem: None,
        }
    }

    #[test]
    fn tooltips_match_the_design_texts() {
        assert_eq!(tooltip(Lang::Ru, &view(TrayState::Idle, Phase::Idle)), "IronMemo — готов к записи");
        assert_eq!(tooltip(Lang::Ru, &view(TrayState::Recording, Phase::Recording)), "Идёт запись · Zoom · 00:12:34");
        assert_eq!(tooltip(Lang::Ru, &view(TrayState::Paused, Phase::Paused)), "Пауза · 00:12:34");
        assert_eq!(tooltip(Lang::Ru, &view(TrayState::Uploading, Phase::Idle)), "Отправка 42 %");
        assert_eq!(tooltip(Lang::Ru, &view(TrayState::Offline, Phase::Idle)), "Нет сети · 2 записи в очереди");
        let mut error = view(TrayState::Error, Phase::Recording);
        error.problem = Some(TrayProblem::Warning(WarningCode::SilenceFromSource));
        assert_eq!(tooltip(Lang::Ru, &error), "Нет звука от Zoom · 00:12:34");
        assert_eq!(tooltip(Lang::En, &view(TrayState::Uploading, Phase::Idle)), "Uploading 42%");

        let mut long = view(TrayState::Recording, Phase::Recording);
        long.source_label = Some("x".repeat(500));
        assert!(tooltip(Lang::En, &long).chars().count() <= TOOLTIP_MAX_CHARS);
    }

    #[test]
    fn the_restart_question_names_its_buttons() {
        let ru = update_prompt(Lang::Ru);
        assert_eq!((ru.restart, ru.later), ("Перезапустить", "Позже"), "the founder's words (D143 follow-up)");
        assert_eq!((update_prompt(Lang::En).restart, update_prompt(Lang::En).later), ("Restart", "Later"));
        for texts in [ru, update_prompt(Lang::En)] {
            assert!(!texts.content.contains("  ") && !texts.fallback.contains("  "), "line continuations left double spaces");
        }
        assert_eq!(menu(Lang::Ru).restart_update, "Перезапустить для обновления");
    }

    #[test]
    fn russian_plurals() {
        let forms = |n| ru_plural(n, "запись", "записи", "записей");
        assert_eq!(forms(1), "запись");
        assert_eq!(forms(2), "записи");
        assert_eq!(forms(5), "записей");
        assert_eq!(forms(11), "записей");
        assert_eq!(forms(21), "запись");
        assert_eq!(forms(112), "записей");
        assert_eq!(resolve(Language::Ru), Lang::Ru);
        assert_eq!(resolve(Language::En), Lang::En);
    }
}
