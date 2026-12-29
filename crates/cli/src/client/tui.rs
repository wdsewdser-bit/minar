//! The full-screen client: the terminal and the loop around the driver, which uses the same calls as the other clients.

use super::{ctrl_c::CtrlC, rpc::Rpc, Error, Result};
use crossterm::{
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use futures_util::StreamExt;
use ratatui::{backend::CrosstermBackend, Terminal};
use reconnect::Reconnect;
use std::{io::IsTerminal, path::PathBuf, time::Duration};

mod driver;
mod hydration;
mod keys;
pub mod model;
mod pending_stop;
mod reconnect;
pub mod render;
#[cfg(test)]
mod tests;

pub use driver::Driver;

/// The terminal in full-screen mode. Dropping it gives the terminal back as it was.
struct Screen {
    keyboard_flags: bool,
}

impl Screen {
    fn open() -> Result<Self> {
        enable_raw_mode()?;
        let mut screen = Self { keyboard_flags: false };
        execute!(std::io::stdout(), EnterAlternateScreen, EnableBracketedPaste, crossterm::cursor::Hide)?;
        if supports_keyboard_enhancement().unwrap_or(false) {
            // With this a terminal tells Shift+Enter from Enter.
            let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
            execute!(std::io::stdout(), PushKeyboardEnhancementFlags(flags))?;
            screen.keyboard_flags = true;
        }
        Ok(screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.keyboard_flags {
            let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
        }
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen, DisableBracketedPaste, crossterm::cursor::Show);
    }
}

pub(super) async fn terminal(rpc: Rpc, selected: Option<String>, new: bool, cwd: Option<PathBuf>) -> Result<i32> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(Error::usage(
            "The full-screen interface needs a terminal. In a pipe or a script use harness run or harness chat",
        ));
    }
    let mut driver = Driver::new(rpc, selected, cwd).await?;
    if new || driver.state.selected.is_none() {
        driver.new_session().await?;
    }
    let mut ctrl_c = CtrlC::listen()?;
    let _screen = Screen::open()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut picture = tokio::time::interval(Duration::from_millis(120));
    picture.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut reconnect: Option<Reconnect> = None;
    loop {
        driver.state.hold_view();
        driver.expire_notice(std::time::Instant::now());
        terminal.draw(|frame| render::draw(frame, &driver.state))?;
        tokio::select! {
            biased;
            () = ctrl_c.pressed() => match driver.interrupt().await {
                Ok(true) => return Ok(130),
                Ok(false) => {}
                Err(error) => driver.state.notice = error.to_string(),
            },
            hydrated = driver.hydrations.next() => driver.show_hydrated(hydrated),
            incoming = driver.rpc.events.recv(), if driver.state.connected => {
                match incoming {
                    Some(value) => {
                        if let Err(error) = driver.apply(value).await {
                            driver.state.notice = error.to_string();
                        }
                    }
                    None => reconnect = Some(driver.connection_lost()),
                }
            }
            result = async { reconnect.as_mut().expect("the connection is lost").attempt().await }, if reconnect.is_some() => {
                let tried = reconnect.take().expect("the connection is lost");
                match result {
                    Ok(replacement) => driver.adopt(replacement),
                    Err(error) => {
                        driver.state.notice = format!("Not connected yet: {error}");
                        reconnect = Some(tried.again(&driver));
                    }
                }
            }
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) => match driver.handle_key(key).await {
                    Ok(true) => return Ok(if driver.exiting_by_interrupt { 130 } else { 0 }),
                    Ok(false) => {}
                    Err(error) => driver.state.notice = error.to_string(),
                },
                Some(Ok(Event::Resize(_, _))) => {}
                Some(Ok(Event::Paste(text))) => driver.state.paste(&text),
                Some(Err(error)) => return Err(error.into()),
                None => return Ok(0),
                _ => {}
            },
            _ = tick.tick(), if driver.state.connected => {
                if let Err(error) = driver.tick().await {
                    driver.state.notice = error.to_string();
                }
            }
            _ = picture.tick(), if driver.state.current().is_some_and(|session| session.run.is_some()) => {
                driver.state.frame += 1;
            }
        }
    }
}
