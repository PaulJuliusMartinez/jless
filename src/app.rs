use std::fmt::Write;
use std::io;
use std::num::NonZeroUsize;
use std::os::fd::AsFd;
use std::rc::Rc;
use std::sync::LazyLock;

use rustyline::history::MemHistory;
use rustyline::Editor;
use termion::event::MouseButton::{WheelDown, WheelUp};
use termion::event::MouseEvent::Press as TermionMousePress;
use termion::event::{Event as TermionEvent, Key};
use termion::raw::RawTerminal;

use crate::action::{Action, CollapseScope, MovementMethod};
use crate::clipboard;
use crate::dimensions::Dimensions;
use crate::document::{Document, WriteOp};
use crate::document_viewer::DocumentViewer;
use crate::rendering::{AnsiColor, Attrs, StyledSegment};
use crate::search::{JumpDirection, SearchDirection};
use crate::status_bar::{CurrentSearchState, StatusBarBottomLine, StatusBarTopLine};
use crate::terminal::{AnsiTerminal, Terminal};
use crate::TerminalSettings;

pub const MAX_BUFFER_SIZE: usize = 9;
const BOTTOM_CHROME_HEIGHT: usize = 2;
const DEFAULT_SCROLLOFF: usize = 2;

// Help contents that we pipe to less.
const HELP: &str = std::include_str!("./sless.help");

static HOME_DIR: LazyLock<Option<String>> = LazyLock::new(|| std::env::var("HOME").ok());

pub struct App<W: std::io::Write + AsFd, D: Document> {
    doc_while_waiting_for_input: Option<D>,
    viewer: Option<DocumentViewer<D>>,
    input_state: InputState,
    // Buffered input for movement commands with counts, e.g. "3j", or multi-character commands,
    // e.g., "zz".
    input_buffer: Vec<u8>,
    message: Option<(String, MessageSeverity)>,

    readline_editor: Editor<(), MemHistory>,
    screen_dimensions: Dimensions,
    viewer_dimensions: Dimensions,

    input_filename: Option<Rc<String>>,
    stdout: RawTerminal<W>,
    clipboard_access_method: Option<clipboard::AccessMethod>,
    // When printing out values, we want there to be empty lines before and after
    // them so they stand on their own. We always print the empty line after (before
    // the "Press any key to continue" message), but we have a fencepost problem for
    // the very first empty line. Note this gets reset after hitting ctrl-z and
    // suspending jless.
    should_print_newline_before_printing_to_terminal: bool,
}

// State to determine how to process the next event input.
#[derive(PartialEq)]
enum InputState {
    Default,
    PendingPCommand,
    PendingYCommand,
    PendingZCommand,
    PendingRepeat(char, Option<usize>),
    WaitingForAnyKeyPress,
}

pub struct Break;
pub struct InputWasEmpty;

#[derive(Copy, Clone, Debug)]
pub enum MessageSeverity {
    Info,
    Warn,
    Error,
}

impl MessageSeverity {
    pub fn attrs(&self) -> Attrs {
        match self {
            MessageSeverity::Info => Attrs::from_ansi_fg(AnsiColor::White),
            MessageSeverity::Warn => Attrs::from_ansi_fg(AnsiColor::Yellow),
            MessageSeverity::Error => Attrs::from_ansi_fg(AnsiColor::Red),
        }
    }
}

enum Command {
    ShowHelp,
    Quit,
    Version,
    WriteFile { filename: String, overwrite: bool },
}

impl Command {
    fn parse(s: &str) -> Result<Command, String> {
        let s = s.trim();
        let (command, args) = match s.split_once(" ") {
            None => (s, ""),
            Some((command, args)) => (command, args.trim()),
        };

        fn ensure_no_args(command: &str, args: &str) -> Result<(), String> {
            if !args.is_empty() {
                return Err(format!("{command} command doesn't take any args"));
            }

            Ok(())
        }

        match command {
            "h" | "help" => {
                ensure_no_args(command, args)?;
                Ok(Command::ShowHelp)
            }
            "q" | "q!" | "quit" | "quit()" | "exit" | "exit()" => {
                ensure_no_args(command, args)?;
                Ok(Command::Quit)
            }
            "version" => {
                ensure_no_args(command, args)?;
                Ok(Command::Version)
            }
            "w" | "w!" | "write" | "write!" => Ok(Command::WriteFile {
                filename: Self::validate_and_expand_filename(args.trim())?,
                overwrite: command.ends_with("!"),
            }),
            _ => Err(format!("Unknown command: {command}")),
        }
    }

    fn validate_and_expand_filename(filename: &str) -> Result<String, String> {
        if filename.is_empty() {
            Err("No filename provided".to_string())
        } else if filename == "~" || filename == "." || filename == ".." || filename.ends_with("/")
        {
            Err("Cannot write to a directory".to_string())
        } else {
            match filename.strip_prefix("~/") {
                None => Ok(filename.to_string()),
                Some(path) => match HOME_DIR.as_deref() {
                    None => Err("Can't resolve $HOME dir".to_string()),
                    Some("") => Err("$HOME is empty".to_string()),
                    Some(home_dir) => Ok(format!("{home_dir}/{path}")),
                },
            }
        }
    }
}

impl<W: std::io::Write + AsFd, D: Document> App<W, D> {
    pub fn new(
        doc: D,
        readline_editor: Editor<(), MemHistory>,
        input_filename: Option<String>,
        stdout: RawTerminal<W>,
    ) -> Self {
        let screen_dimensions = Dimensions::default();
        let viewer_dimensions = Self::compute_viewer_dimensions(screen_dimensions);

        App {
            doc_while_waiting_for_input: Some(doc),
            viewer: None,
            input_state: InputState::Default,
            input_buffer: vec![],
            message: None,
            screen_dimensions,
            viewer_dimensions,
            readline_editor,
            input_filename: input_filename.map(Rc::new),
            stdout,
            clipboard_access_method: clipboard::default_access_method(),
            should_print_newline_before_printing_to_terminal: true,
        }
    }

    fn collapse_action(ch: char, levels: Option<usize>) -> Option<Action> {
        debug_assert!(matches!(ch, 'c' | 'e' | 'C' | 'E'));

        let scope = match ch {
            'c' | 'e' => CollapseScope::NodeOnly,
            'C' | 'E' => CollapseScope::NodeAndSiblings,
            _ => unreachable!(),
        };

        match ch {
            'c' | 'C' => Some(Action::CollapseNode(scope, levels)),
            'e' | 'E' => Some(Action::ExpandNode(scope, levels)),
            _ => unreachable!(),
        }
    }

    pub fn handle_tty_event(&mut self, tty_event: TermionEvent) -> Option<Break> {
        // Handle this state separately. Technically this will also trigger on any mouse events,
        // but we disable mouse input when we enter this state, so it shouldn't be a problem.
        if matches!(self.input_state, InputState::WaitingForAnyKeyPress) {
            self.switch_back_to_jless_after_printing();
            self.input_state = InputState::Default;
            self.draw_screen();
            return None;
        }

        // Handle this separately.
        if matches!(tty_event, TermionEvent::Key(Key::Ctrl('z'))) {
            self.suspend();
            self.draw_screen();
            return None;
        }

        let action = match tty_event {
            TermionEvent::Unsupported(_) => return None,
            TermionEvent::Mouse(mouse_event) => {
                let action = match mouse_event {
                    TermionMousePress(WheelUp, _, _) => Some(Action::ScrollViewportUp(3)),
                    TermionMousePress(WheelDown, _, _) => Some(Action::ScrollViewportDown(3)),
                    _ => return None,
                };

                self.input_state = InputState::Default;
                self.input_buffer.clear();

                action
            }
            TermionEvent::Key(key_event) => match self.input_state {
                InputState::WaitingForAnyKeyPress => {
                    // Shouldn't happen; handled above.
                    None
                }
                InputState::PendingPCommand => {
                    self.input_state = InputState::Default;
                    self.input_buffer.clear();

                    if let Key::Char(ch) = key_event {
                        if self.print_to_terminal(ch) {
                            self.input_state = InputState::WaitingForAnyKeyPress;
                            // Exit right away; don't re-draw the screen.
                            return None;
                        }
                    }

                    None
                }
                InputState::PendingYCommand => {
                    self.input_state = InputState::Default;
                    self.input_buffer.clear();

                    if let Key::Char(ch) = key_event {
                        self.copy_to_clipboard(ch);
                    }

                    None
                }
                InputState::PendingZCommand => {
                    self.input_state = InputState::Default;
                    self.input_buffer.clear();
                    match key_event {
                        Key::Char('t') => Some(Action::MoveFocusedElemToTop),
                        Key::Char('z') => Some(Action::MoveFocusedElemToCenter),
                        Key::Char('b') => Some(Action::MoveFocusedElemToBottom),
                        _ => None,
                    }
                }
                InputState::PendingRepeat(prev_ch, count) => match key_event {
                    Key::Char(ch @ ('c' | 'C' | 'e' | 'E')) if prev_ch == ch => {
                        self.input_state = InputState::Default;
                        self.input_buffer.clear();

                        let scope = CollapseScope::NodeAndSiblings;
                        match ch {
                            'c' | 'C' => Some(Action::CollapseNode(scope, count)),
                            'e' | 'E' => Some(Action::ExpandNode(scope, count)),
                            _ => unreachable!(),
                        }
                    }
                    _ => {
                        // If we don't repeat the character, we reset our input state and
                        // reprocess it as a regular event.
                        self.input_state = InputState::Default;
                        self.input_buffer.clear();
                        return self.handle_tty_event(tty_event);
                    }
                },
                InputState::Default => match key_event {
                    Key::Char('q') | Key::Ctrl('c') => {
                        // Immediately return; we are quitting the program.
                        return Some(Break);
                    }
                    Key::Char(ch @ '0'..='9') => {
                        if ch == '0' && self.input_buffer.is_empty() {
                            Some(Action::MoveCursorToFirstSibling)
                        } else {
                            self.buffer_input(ch as u8);
                            None
                        }
                    }
                    Key::Char('p') => {
                        self.input_state = InputState::PendingPCommand;
                        self.input_buffer.clear();
                        self.buffer_input(b'p');
                        None
                    }
                    Key::Char('y') => {
                        self.input_state = InputState::PendingYCommand;
                        self.input_buffer.clear();
                        self.buffer_input(b'y');
                        None
                    }
                    Key::Char('z') => {
                        self.input_state = InputState::PendingZCommand;
                        self.input_buffer.clear();
                        self.buffer_input(b'z');
                        None
                    }
                    Key::Char(ch @ ('c' | 'e' | 'C' | 'E')) => {
                        let levels = match ch {
                            'c' | 'e' => {
                                let count =
                                    self.try_parse_input_buffer_as_number_without_clearing();
                                Some(count.unwrap_or(1))
                            }
                            'C' | 'E' => {
                                // Deep collapse/expand doesn't take an argument
                                self.input_buffer.clear();
                                None
                            }
                            _ => unreachable!(),
                        };

                        self.input_state = InputState::PendingRepeat(ch, levels);
                        self.buffer_input(ch as u8);

                        let scope = CollapseScope::NodeOnly;
                        match ch {
                            'c' | 'C' => Some(Action::CollapseNode(scope, levels)),
                            'e' | 'E' => Some(Action::ExpandNode(scope, levels)),
                            _ => unreachable!(),
                        }
                    }
                    // These inputs always clear [input_buffer]. (Some of them may use it.)
                    _ => {
                        let count = self.try_parse_input_buffer_as_number();
                        let count_or_1 = count.unwrap_or(1);

                        let action = match key_event {
                            Key::Down | Key::Char('j') | Key::Ctrl('n') => {
                                Some(Action::MoveCursorDown(count_or_1))
                            }
                            Key::Up | Key::Char('k') | Key::Ctrl('p') => {
                                Some(Action::MoveCursorUp(count_or_1))
                            }
                            Key::Right | Key::Char('l') => {
                                Some(Action::ExpandOrMoveCursorRightOrDown)
                            }
                            Key::Left | Key::Char('h') => {
                                Some(Action::CollapseOrMoveCursorLeftOrUp)
                            }
                            Key::Char('H') => Some(Action::MoveCursorLeftOrUpWithoutCollapsing),
                            Key::Char('$') => Some(Action::MoveCursorToLastSibling),
                            Key::Char('J') => {
                                Some(Action::MoveCursorToNextSiblingOrDown(count_or_1))
                            }
                            Key::Char('K') => Some(Action::MoveCursorToPrevSiblingOrUp(count_or_1)),
                            Key::Char('w') => {
                                Some(Action::MoveCursorToNextIndentationChange(count_or_1))
                            }
                            Key::Char('b') => {
                                Some(Action::MoveCursorToPrevIndentationChange(count_or_1))
                            }
                            Key::Home => Some(Action::FocusTop),
                            Key::End => Some(Action::FocusBottom),
                            Key::Char('g') => match count.and_then(NonZeroUsize::new) {
                                None => Some(Action::FocusTop),
                                Some(n) => Some(Action::MoveToLineNumber(n)),
                            },
                            Key::Char('G') => match count.and_then(NonZeroUsize::new) {
                                None => Some(Action::FocusBottom),
                                Some(n) => Some(Action::MoveToLineNumber(n)),
                            },
                            Key::Char(ch @ ('-' | '=' | '_' | '+')) => {
                                let levels = count_or_1;
                                let scope = match ch {
                                    '-' | '=' => CollapseScope::NodeOnly,
                                    '_' | '+' => CollapseScope::NodeAndSiblings,
                                    _ => unreachable!(),
                                };

                                let action = match ch {
                                    '-' | '_' => Action::CollapseMore(scope, levels),
                                    '=' | '+' => Action::ExpandMore(scope, levels),
                                    _ => unreachable!(),
                                };

                                Some(action)
                            }
                            Key::Ctrl('e') => Some(Action::ScrollViewportDown(count_or_1)),
                            Key::Ctrl('y') => Some(Action::ScrollViewportUp(count_or_1)),
                            Key::PageDown => Some(Action::PageDown(count_or_1)),
                            Key::PageUp => Some(Action::PageUp(count_or_1)),
                            Key::Ctrl('d') => {
                                let count = count.and_then(NonZeroUsize::new);
                                Some(Action::JumpDown(count))
                            }
                            Key::Ctrl('u') => {
                                let count = count.and_then(NonZeroUsize::new);
                                Some(Action::JumpUp(count))
                            }
                            Key::Char('/') => self.get_search_input_and_start_search(
                                SearchDirection::Forward,
                                count_or_1,
                            ),
                            Key::Char('?') => self.get_search_input_and_start_search(
                                SearchDirection::Reverse,
                                count_or_1,
                            ),
                            Key::Char('*') => self.get_search_input_under_cursor_and_start_search(
                                SearchDirection::Forward,
                                count_or_1,
                            ),
                            Key::Char('#') => self.get_search_input_under_cursor_and_start_search(
                                SearchDirection::Reverse,
                                count_or_1,
                            ),
                            Key::Char('n') => self.move_to_search_match(
                                MovementMethod::MoveCursor,
                                JumpDirection::Next,
                                count_or_1,
                            ),
                            Key::Char('N') => self.move_to_search_match(
                                MovementMethod::MoveCursor,
                                JumpDirection::Prev,
                                count_or_1,
                            ),
                            Key::Ctrl('f') => self.move_to_search_match(
                                MovementMethod::ScrollViewport,
                                JumpDirection::Next,
                                count_or_1,
                            ),
                            Key::Ctrl('g') => self.move_to_search_match(
                                MovementMethod::ScrollViewport,
                                JumpDirection::Prev,
                                count_or_1,
                            ),
                            Key::Esc => {
                                if let Some(search_state) =
                                    self.viewer.as_mut().and_then(|v| v.search_state.as_mut())
                                {
                                    search_state.stop_searching();
                                }
                                None
                            }
                            Key::F(1) => {
                                self.show_help();
                                None
                            }
                            Key::Char(':') => {
                                if let Some(command) = self.readline(":") {
                                    match Command::parse(&command) {
                                        Ok(Command::ShowHelp) => {
                                            self.show_help();
                                        }
                                        Ok(Command::Quit) => {
                                            return Some(Break);
                                        }
                                        Ok(Command::Version) => {
                                            let version = format!(
                                                "Version: {}",
                                                crate::version::for_version_command()
                                            );
                                            self.set_info_message(version);
                                        }
                                        Ok(Command::WriteFile {
                                            filename,
                                            overwrite,
                                        }) => {
                                            self.start_writing_file(filename, overwrite);
                                        }
                                        Err(err) => {
                                            self.set_warning_message(err);
                                        }
                                    }
                                }

                                None
                            }
                            _ => None,
                        };
                        self.input_buffer.clear();
                        action
                    }
                },
            },
        };

        if let (Some(viewer), Some(action)) = (&mut self.viewer, action) {
            viewer.do_action(action);
        }

        self.draw_screen();
        self.message = None;

        None
    }

    // Someday: Do something here.
    pub fn handle_tty_input_error(&mut self, io_error: io::Error) {
        eprintln!("TTY Input Error: {io_error:?}");
    }

    pub fn handle_data_input_error(&mut self, io_error: io::Error) {
        eprintln!("Data Input Error: {io_error:?}");
    }

    pub fn handle_window_resize(&mut self, new_dimensions: Dimensions, should_draw_screen: bool) {
        self.screen_dimensions = new_dimensions;
        self.viewer_dimensions = Self::compute_viewer_dimensions(new_dimensions);

        if let Some(viewer) = &mut self.viewer {
            viewer.resize(self.viewer_dimensions);
        }

        if should_draw_screen {
            self.draw_screen();
        }
    }

    fn compute_viewer_dimensions(screen_dimensions: Dimensions) -> Dimensions {
        let height = screen_dimensions
            .height
            .saturating_sub(BOTTOM_CHROME_HEIGHT);

        Dimensions {
            height,
            ..screen_dimensions
        }
    }

    pub fn handle_document_data(&mut self, data: Option<&[u8]>) -> Option<InputWasEmpty> {
        let mut set_error_message = false;

        if let Some(viewer) = &mut self.viewer {
            match data {
                None => viewer.document_eof(),
                Some(data) => viewer.append_document_data(data),
            }

            let file_write_errors = viewer.doc.write_additional_data_to_files();
            if !file_write_errors.is_empty() {
                set_error_message = true;
                self.set_error_message(Self::writing_files_error_message(file_write_errors));
            }
        }

        if let Some(doc) = &mut self.doc_while_waiting_for_input {
            match data {
                None => doc.eof(),
                Some(data) => doc.append(data),
            }

            if let Some((top_screen_line, cursor)) = doc.top_screen_line_and_cursor() {
                let doc = self.doc_while_waiting_for_input.take().unwrap();
                let viewer = DocumentViewer::new(
                    doc,
                    top_screen_line,
                    cursor,
                    self.viewer_dimensions,
                    DEFAULT_SCROLLOFF,
                );
                self.viewer = Some(viewer);
            } else {
                // If we don't have any data in the doc, and we just saw EOF, then the input
                // must have been empty.
                if data.is_none() {
                    return Some(InputWasEmpty);
                }
            }
        }

        if let Some(viewer) = &self.viewer {
            let showing_matches = if let Some(search_state) = &viewer.search_state {
                search_state.should_show_matches()
            } else {
                false
            };

            if showing_matches
                || viewer.should_draw_screen_after_appended_data()
                || set_error_message
            {
                self.draw_screen();
            }
        }

        None
    }

    fn writing_files_error_message(results: Vec<(String, io::Error)>) -> String {
        let num_errs = results.len();
        let mut err_message = if num_errs == 1 {
            "Error writing to file: "
        } else {
            "Error writing files: "
        }
        .to_string();

        for (filename, err) in results.into_iter() {
            if num_errs == 1 {
                let _ = write!(err_message, "{err}");
            } else {
                let _ = write!(err_message, "{filename}: {err}");
            }
        }

        err_message
    }

    fn suspend(&mut self) {
        use std::io::Write;

        // Restore terminal prior to suspending
        let _ = self.stdout.suspend_raw_mode();
        let _ = TerminalSettings::disable_jless_settings();
        let _ = std::io::stdout().flush();

        unsafe {
            libc::kill(0, libc::SIGSTOP);
        }

        // Now that there is more regular terminal output, we'll need to
        // print a newline again before printing values to the terminal.
        self.should_print_newline_before_printing_to_terminal = true;

        let _ = TerminalSettings::enable_jless_settings();
        let _ = self.stdout.activate_raw_mode();
        let _ = std::io::stdout().flush();
    }

    pub fn suspend_raw_mode(&mut self) {
        let _ = self.stdout.suspend_raw_mode();
    }

    fn show_help(&mut self) {
        use std::io::Write;

        // less also uses the alternate screen, so we first clear the screen.
        // We don't switch back to the main screen, otherwise there's a flicker.
        let _ = write!(self.stdout, "\x1b[2J");
        let _ = std::io::stdout().flush();

        let child = std::process::Command::new("less")
            .arg("-r")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::inherit())
            .spawn();

        match child {
            Ok(mut child) => {
                if let Some(ref mut stdin) = child.stdin {
                    let _ = stdin.write(HELP.as_bytes());
                    let _ = stdin.flush();
                }
                let _ = child.wait();
            }
            Err(err) => {
                self.set_error_message(format!("Error piping help documentation to less: {err}"));
            }
        }

        // Make sure to restore any settings that less might have messed with.
        let _ = TerminalSettings::enable_jless_settings();
        let _ = std::io::stdout().flush();
    }

    fn buffer_input(&mut self, ch: u8) {
        // Don't buffer leading 0s.
        if self.input_buffer.is_empty() && ch == b'0' {
            return;
        }

        if self.input_buffer.len() >= MAX_BUFFER_SIZE {
            self.input_buffer.rotate_left(1);
            self.input_buffer.pop();
        }

        self.input_buffer.push(ch);
    }

    fn try_parse_input_buffer_as_number_without_clearing(&mut self) -> Option<usize> {
        let n = str::parse::<usize>(std::str::from_utf8(&self.input_buffer).unwrap());
        n.ok()
    }

    fn try_parse_input_buffer_as_number(&mut self) -> Option<usize> {
        let n = self.try_parse_input_buffer_as_number_without_clearing();
        self.input_buffer.clear();
        n
    }

    fn set_info_message(&mut self, s: String) {
        self.message = Some((s, MessageSeverity::Info));
    }

    fn set_warning_message(&mut self, s: String) {
        self.message = Some((s, MessageSeverity::Warn));
    }

    fn set_error_message(&mut self, s: String) {
        self.message = Some((s, MessageSeverity::Error));
    }

    fn get_search_input_and_start_search(
        &mut self,
        search_direction: SearchDirection,
        count: usize,
    ) -> Option<Action> {
        let search_input = self.readline(search_direction.prompt_str())?;
        self.start_search(search_input, search_direction, count)
    }

    fn get_search_input_under_cursor_and_start_search(
        &mut self,
        search_direction: SearchDirection,
        count: usize,
    ) -> Option<Action> {
        let search_input = if let Some(viewer) = &self.viewer {
            match viewer.get_search_input_under_cursor() {
                Some(search_input) => search_input,
                None => {
                    self.set_warning_message("No search target under cursor".to_string());
                    return None;
                }
            }
        } else {
            // Provide an empty string if there's no viewer so that we can handle the
            // no viewer case consistently in `start_search`.
            String::new()
        };

        self.start_search(search_input, search_direction, count)
    }

    fn start_search(
        &mut self,
        search_input: String,
        search_direction: SearchDirection,
        count: usize,
    ) -> Option<Action> {
        let Some(viewer) = &mut self.viewer else {
            // TODO: Display error: "Waiting for input", but eventually store the search
            // input, and give it to the viewer later. (Once we do that though, we still
            // need to check for an empty input.
            return None;
        };

        // In vim, /<CR> or ?<CR> is a longcut for repeating the previous search.
        if search_input.is_empty() {
            if viewer.has_initialized_search_state() {
                viewer.set_search_direction(search_direction);
                return self.move_to_search_match(
                    MovementMethod::MoveCursor,
                    JumpDirection::Next,
                    count,
                );
            } else {
                self.set_warning_message("No search input".to_string());
                return None;
            }
        }

        match viewer.initialize_search(search_input, search_direction) {
            Ok(()) => {
                self.move_to_search_match(MovementMethod::MoveCursor, JumpDirection::Next, count)
            }
            Err(err) => {
                self.set_error_message(err);
                None
            }
        }
    }

    fn move_to_search_match(
        &mut self,
        movement_method: MovementMethod,
        jump_direction: JumpDirection,
        jumps: usize,
    ) -> Option<Action> {
        let Some(viewer) = &self.viewer else {
            self.set_warning_message("Still waiting for input...".to_string());
            return None;
        };

        match &viewer.search_state {
            None => {
                self.set_info_message("Type / to search".to_string());
                None
            }
            Some(search_state) => {
                if search_state.num_matches() > 0 {
                    Some(Action::MoveToSearchMatch(
                        movement_method,
                        jump_direction,
                        jumps,
                    ))
                } else {
                    self.set_warning_message(format!(
                        "Pattern not found: {}",
                        search_state.search_input()
                    ));
                    None
                }
            }
        }
    }

    fn readline(&mut self, prompt: &str) -> Option<String> {
        let mut terminal = AnsiTerminal::new(String::new());
        let _ = write!(self.stdout, "{}", termion::cursor::Show);
        let _ = terminal.position_cursor(1, self.screen_dimensions.height as u16);
        let _ = terminal.flush_contents(&mut self.stdout);

        let result = self.readline_editor.readline(prompt);
        let _ = write!(self.stdout, "{}", termion::cursor::Hide);

        result.ok()
    }

    fn print_to_terminal(&mut self, ch: char) -> bool {
        use std::io::Write;

        let Some(viewer) = &self.viewer else {
            self.set_warning_message("can't print; still waiting for input".to_string());
            return false;
        };

        let op = WriteOp::Print;
        let print_target = match viewer
            .doc
            .validate_write_target(&viewer.current_focus, op, ch)
        {
            Ok(target) => target,
            Err(err) => {
                self.set_warning_message(err);
                return false;
            }
        };

        // Suspend raw mode and switch back to the main screen.
        let _ = self.stdout.suspend_raw_mode();
        let _ = TerminalSettings::disable_jless_settings();
        let _ = std::io::stdout().flush();

        if self.should_print_newline_before_printing_to_terminal {
            let _ = write!(self.stdout, "\n");
            self.should_print_newline_before_printing_to_terminal = false;
        }

        let success;
        match viewer.doc.write_target(&mut self.stdout, op, print_target) {
            Ok(()) => {
                success = true;
                let _ = write!(self.stdout, "\nPress any key to continue");
            }
            Err(err) => {
                success = false;
                let _ = TerminalSettings::enable_jless_settings();
                self.set_error_message(format!("Error printing to terminal: {err}"));
            }
        }

        let _ = self.stdout.activate_raw_mode();
        let _ = std::io::stdout().flush();

        success
    }

    fn switch_back_to_jless_after_printing(&mut self) {
        use std::io::Write;
        // \r to move cursor back to start of line, then ESC [ K to clear to end of line,
        // clearing the "Press any key to continue" message.
        let _ = write!(self.stdout, "\r\x1b[K");
        let _ = TerminalSettings::enable_jless_settings();
        let _ = std::io::stdout().flush();
    }

    fn copy_to_clipboard(&mut self, ch: char) {
        let Some(access_method) = &self.clipboard_access_method else {
            self.set_error_message("Don't know how to access clipboard".to_string());
            return;
        };

        let Some(viewer) = &self.viewer else {
            self.set_warning_message(
                "can't copy to clipboard; still waiting for input".to_string(),
            );
            return;
        };

        let mut sink = match clipboard::start_copy(access_method) {
            Ok(sink) => sink,
            Err(err) => {
                self.set_error_message(err);
                return;
            }
        };

        let op = WriteOp::Yank;
        let yank_target = match viewer
            .doc
            .validate_write_target(&viewer.current_focus, op, ch)
        {
            Ok(target) => target,
            Err(err) => {
                self.set_warning_message(err);
                return;
            }
        };

        match viewer.doc.write_target(&mut sink, op, yank_target) {
            Ok(()) => (),
            Err(err) => self.set_error_message(format!("Error writing to clipboard cmd: {err}")),
        }

        match sink.finish_copy() {
            Ok(()) => (),
            Err(err) => self.set_error_message(err),
        }
    }

    fn start_writing_file(&mut self, filename: String, overwrite: bool) {
        use std::fs::File;
        use std::io::ErrorKind;

        let Some(viewer) = &mut self.viewer else {
            self.set_warning_message(
                "can't write to file yet; still waiting for input".to_string(),
            );
            return;
        };

        let file = if overwrite {
            File::create(&filename)
        } else {
            File::create_new(&filename)
        };

        let Ok(file) = file else {
            let err = file.unwrap_err();
            if matches!(err.kind(), ErrorKind::AlreadyExists) {
                self.set_warning_message("File already exists (use '!' to overwrite)".to_string());
            } else {
                self.set_error_message(format!("Error opening file: {err}"));
            }
            return;
        };

        match viewer.doc.write_to_file(filename, file) {
            Ok(()) => (),
            Err(err) => self.set_error_message(format!("Error writing to file: {err}")),
        }
    }

    fn draw_screen(&mut self) {
        // It seems safer to guard against this here, than trying to make sure to remember
        // to do it everywhere we call `draw_screen`.
        if matches!(self.input_state, InputState::WaitingForAnyKeyPress) {
            return;
        }

        let mut terminal = AnsiTerminal::new(String::new());

        match &mut self.viewer {
            None => {
                let state = if self.doc_while_waiting_for_input.is_some() {
                    "Waiting for input..."
                } else {
                    // Someday: Or "file was empty" ?
                    "Received no input..."
                };
                let _ = write!(terminal, "{}", state);
            }
            Some(viewer) => {
                if viewer.dimensions_are_too_small_to_show_content() {
                    let _ = terminal.clear_screen();
                    let _ = terminal.position_cursor(1, 1);
                    let _ = terminal.write_str("Resize screen");
                    let _ = terminal.flush_contents(&mut self.stdout);
                    return;
                }

                let (rows, doc_content) = viewer.render();

                let mut row = 1;
                for row_segments in rows.into_iter() {
                    Self::draw_row(row, &mut terminal, row_segments, doc_content);

                    row += 1;
                }

                let status_bar_top_line_segments = StatusBarTopLine {
                    path_to_cursor: viewer
                        .doc
                        .path_to_cursor(&viewer.current_focus)
                        .map(Rc::new),
                    filepath: self.input_filename.clone(),
                }
                .render(self.screen_dimensions.width);

                Self::draw_row(
                    row,
                    &mut terminal,
                    status_bar_top_line_segments,
                    "".as_bytes(),
                );

                let input_buffer = if self.input_buffer.is_empty() {
                    None
                } else {
                    Some(Rc::new(
                        std::str::from_utf8(&self.input_buffer)
                            .expect("input buffer is only ASCII")
                            .to_string(),
                    ))
                };

                let search_state = match &viewer.search_state {
                    None => None,
                    Some(search_state) => {
                        if search_state.should_show_matches() {
                            Some(CurrentSearchState {
                                search_direction: search_state.search_direction(),
                                search_input: Rc::new(search_state.search_input().to_string()),
                                last_jump: search_state.last_jump().cloned(),
                                num_matches: search_state.num_matches(),
                            })
                        } else {
                            None
                        }
                    }
                };

                let status_bar_bottom_line_segments = StatusBarBottomLine {
                    message: self
                        .message
                        .as_ref()
                        .map(|(s, sev)| (Rc::new(s.clone()), *sev)),
                    search_state,
                    input_buffer,
                }
                .render(self.screen_dimensions.width);

                Self::draw_row(
                    row + 1,
                    &mut terminal,
                    status_bar_bottom_line_segments,
                    "".as_bytes(),
                );
            }
        }

        let _ = terminal.position_cursor(1, 1);
        let _ = terminal.flush_contents(&mut self.stdout);
    }

    fn draw_row(
        row: u16,
        terminal: &mut AnsiTerminal,
        segments: Vec<StyledSegment>,
        doc_content: &[u8],
    ) {
        let _ = terminal.position_cursor(1, row);
        let _ = terminal.clear_line();
        let _ = terminal.reset_style();

        for segment in segments.into_iter() {
            let StyledSegment { attrs, content } = segment;

            let _ = terminal.set_fg(attrs.fg.to_terminal_color());
            let _ = terminal.set_bg(attrs.bg.to_terminal_color());
            let _ = terminal.set_bold(attrs.bold);
            let _ = terminal.set_dimmed(attrs.dimmed);
            let _ = terminal.set_inverted(attrs.inverted);

            let bytes = content.as_bytes(doc_content);
            let _ = match std::str::from_utf8(bytes) {
                Ok(s) => write!(terminal, "{s}"),
                Err(_) => write!(terminal, "INVALID SEGMENT"),
            };
        }

        let _ = terminal.reset_style();
        let _ = terminal.clear_rest_of_line();
    }
}
