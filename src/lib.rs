//! SOPS: edit SOPS-encrypted files as plaintext in an OpenIDEA content tab.
//!
//! Plaintext only ever lives in the tab and in sops's own temp file: decrypting
//! reads `sops decrypt` from stdout, and saving pipes the tab's text into
//! `sops edit`, which rewrites the encrypted file itself.
//!
//! The tab is a document session (`[contributes.documentSessions]`): it opens
//! empty and the IDE asks for the text afterwards. An ordinary content tab's
//! text is written into the IDE's saved editor session; a document session is
//! left out of session restore and recently closed tabs.

use openidea_plugin::host::{self, Command};
use openidea_plugin::{
    ContentAction, ContentTab, ContentTabAction, ContentTabReply, Error, Event, Invocation,
    LogLevel, Plugin, ProcessOutput, register_plugin,
};

const SOPS: &str = "sops";
const SAVE_ACTION: &str = "save";
/// Must match `loadAction` and `closeAction` in the manifest's `documentSessions`.
const LOAD_ACTION: &str = "load";
const CLOSE_ACTION: &str = "close";

/// Storage key of the number that makes each session's tab key unique.
const SESSION_COUNTER: &str = "next-session";

/// Context key behind the editor-title button: `plugin.del.sops.encrypted`.
const ENCRYPTED_KEY: &str = "encrypted";

/// `sops edit` exits with this when the editor left the document unchanged.
const SOPS_UNCHANGED: i32 = 200;

/// Stands in for an interactive editor: copies stdin over the temp file sops
/// passes as `$1`. On invalid input sops re-opens the editor in a loop; stdin
/// is at EOF by then, so the second call must fail to make sops give up.
const STDIN_EDITOR: &str =
    r#"sh -c 't=$(cat; echo x); [ "$t" != x ] || exit 1; printf %s "${t%x}" > "$1"' sops-stdin"#;

#[derive(Default)]
pub struct Main;

impl Plugin for Main {
    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "edit" => {
                open_session(ctx)?;
                Ok(None)
            }
            _ => Err(format!("unknown command {id}").into()),
        }
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        let editor_changed = events.iter().any(|e| {
            matches!(
                e,
                Event::EditorFocused(_) | Event::FileOpened(_) | Event::FileSaved(_)
            )
        });
        if editor_changed {
            mark_focused_editor(ctx);
        }
        for action in events.iter().filter_map(Event::content_tab_action) {
            let reply = answer(&action, ctx);
            if let Err(e) = host::reply_content_tab(&action.request_id, &reply) {
                host::log(
                    LogLevel::Error,
                    &format!(
                        "could not answer {} for {}: {e:?}",
                        action.action, action.key
                    ),
                );
            }
        }
    }
}

/// Shows or hides the editor-title button for the window's focused editor.
fn mark_focused_editor(ctx: &Invocation) {
    let encrypted = ctx
        .editor()
        .and_then(|e| e.document().ok())
        .is_some_and(|d| looks_encrypted(&d.text));
    if let Err(e) = host::set_context(ENCRYPTED_KEY, encrypted) {
        host::log(
            LogLevel::Error,
            &format!("could not update the {ENCRYPTED_KEY} context key: {e:?}"),
        );
    }
}

/// Whether `text` is a SOPS document. Every one carries an encrypted MAC, and its
/// metadata sits under a `sops` key whose spelling depends on the file format.
fn looks_encrypted(text: &str) -> bool {
    text.contains("ENC[AES256_GCM,data:")
        && (text.contains("\"sops\":")
            || text.lines().any(|l| {
                l.starts_with("sops:") || l.starts_with("[sops]") || l.starts_with("sops_mac=")
            }))
}

/// Opens an empty, locked tab for the selected or focused file. The IDE then
/// sends [`LOAD_ACTION`], which is when the file is decrypted.
fn open_session(ctx: &Invocation) -> Result<(), Error> {
    let path = ctx
        .selected_paths()
        .into_iter()
        .next()
        .or_else(|| ctx.editor().map(|e| e.path()))
        .ok_or("no file is selected or open")?;

    let key = fresh_key(&path)?;
    host::storage::set(&key, &path)?;
    let name = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_owned();
    let action = |id: &str, label: &str| ContentAction {
        id: id.into(),
        label: label.into(),
        ..Default::default()
    };
    host::open_content_tab(&ContentTab {
        key,
        title: format!("{name} (decrypted)"),
        file_name: Some(name),
        language: None,
        content: String::new(),
        read_only: true,
        actions: vec![
            action(LOAD_ACTION, "Decrypt"),
            action(CLOSE_ACTION, "Close"),
            ContentAction {
                primary: true,
                save: true,
                ..action(SAVE_ACTION, "Encrypt & Save")
            },
        ],
    })
}

fn answer(action: &ContentTabAction, ctx: &Invocation) -> ContentTabReply {
    let result = match action.action.as_str() {
        LOAD_ACTION => load(action, ctx),
        SAVE_ACTION => save(action, ctx),
        CLOSE_ACTION => close(action),
        other => Err(format!("unknown action {other}").into()),
    };
    result.unwrap_or_else(|e| ContentTabReply {
        error: Some(message(&e)),
        ..Default::default()
    })
}

/// Decrypts the session's file and unlocks the tab with its text.
fn load(action: &ContentTabAction, ctx: &Invocation) -> Result<ContentTabReply, Error> {
    let path = linked_path(&action.key)?;
    let _task = host::begin_task("Decrypting with SOPS", false);
    let out = host::run_command(
        &Command::new(SOPS).args(["decrypt", &path]),
        ctx.project().as_ref(),
        None,
    )?;
    if out.status != Some(0) {
        return Err(sops_failure(&out).into());
    }
    Ok(ContentTabReply {
        content: Some(out.stdout),
        read_only: Some(false),
        ..Default::default()
    })
}

/// Re-encrypts the tab's text into its file.
fn save(action: &ContentTabAction, ctx: &Invocation) -> Result<ContentTabReply, Error> {
    // An empty stdin is also how the editor shim detects sops's retry, so it can't carry one.
    if action.content.is_empty() {
        return Err("refusing to save an empty document".into());
    }
    let path = linked_path(&action.key)?;

    let _task = host::begin_task("Encrypting with SOPS", false);
    let cmd = Command::new(SOPS)
        .args(["edit", &path])
        .env("SOPS_EDITOR", STDIN_EDITOR);
    let out = host::run_command(&cmd, ctx.project().as_ref(), Some(&action.content))?;
    let status = match out.status {
        Some(0) => "Encrypted and saved",
        Some(SOPS_UNCHANGED) => "No changes",
        _ => return Err(sops_failure(&out).into()),
    };
    Ok(ContentTabReply {
        saved: Some(true),
        status: Some(status.into()),
        ..Default::default()
    })
}

/// Forgets the session once its tab is gone.
fn close(action: &ContentTabAction) -> Result<ContentTabReply, Error> {
    host::storage::delete(&action.key)?;
    Ok(ContentTabReply {
        saved: Some(true),
        ..Default::default()
    })
}

fn linked_path(key: &str) -> Result<String, Error> {
    host::storage::get(key)?
        .ok_or_else(|| "this tab is no longer linked to a file; reopen it".into())
}

fn sops_failure(out: &ProcessOutput) -> String {
    let detail: Vec<&str> = out
        .stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("Could not run editor"))
        .collect();
    if detail.is_empty() {
        match out.status {
            Some(code) => format!("sops exited with status {code}"),
            None => "sops was killed by a signal".into(),
        }
    } else {
        detail.join("\n")
    }
}

fn message(e: &Error) -> String {
    match e {
        Error::Failed(m) | Error::Invalid(m) | Error::NotFound(m) => m.clone(),
        Error::Denied(cap) => format!("the {cap} permission is not granted"),
        other => format!("{other:?}"),
    }
}

/// A document session needs a tab key the IDE has not seen before, so each one
/// takes the next number. Keys are capped at 128 characters, hence the path is
/// hashed (FNV-1a) rather than used as is.
fn fresh_key(path: &str) -> Result<String, Error> {
    let n = host::storage::get(SESSION_COUNTER)?
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    host::storage::set(SESSION_COUNTER, &(n + 1).to_string())?;
    let hash = path.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    Ok(format!("sops-{hash:016x}-{n}"))
}

register_plugin!(Main);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::ContextValue;
    use openidea_plugin::mock::MockHost;

    const PATH: &str = "/project/secrets.enc.yaml";

    /// A host holding exactly the capabilities the manifest requires.
    fn granted() -> MockHost {
        MockHost::install().with_capabilities(&["editor.read", "events", "process:sops", "storage"])
    }

    fn ok(stdout: &str) -> Result<ProcessOutput, Error> {
        Ok(ProcessOutput {
            status: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }

    fn failed(status: i32, stderr: &str) -> Result<ProcessOutput, Error> {
        Ok(ProcessOutput {
            status: Some(status),
            stdout: String::new(),
            stderr: stderr.into(),
        })
    }

    /// Runs the command on [`PATH`] and returns the new session's tab key.
    fn open(host: &MockHost) -> String {
        host.select_paths(&[PATH]);
        let before = host.storage();
        Main.run_command("edit", &host.invocation(), None).unwrap();
        host.storage()
            .into_iter()
            .find(|(k, v)| v == PATH && !before.contains_key(k))
            .map(|(k, _)| k)
            .expect("the command links a session to the file")
    }

    fn action(key: &str, action: &str, content: &str) -> ContentTabAction {
        ContentTabAction {
            request_id: "r1".into(),
            key: key.into(),
            action: action.into(),
            content: content.into(),
        }
    }

    const MAC: &str = "ENC[AES256_GCM,data:abc,iv:def,tag:ghi,type:str]";

    #[test]
    fn recognises_sops_documents_by_format() {
        let cases = [
            ("yaml", format!("a: {MAC}\nsops:\n    mac: {MAC}\n"), true),
            (
                "json",
                format!("{{\"a\": \"{MAC}\", \"sops\": {{\"mac\": \"{MAC}\"}}}}"),
                true,
            ),
            ("dotenv", format!("A={MAC}\nsops_mac={MAC}\n"), true),
            (
                "ini",
                format!("[s]\na = {MAC}\n\n[sops]\nmac = {MAC}\n"),
                true,
            ),
            ("plain yaml", "a: one\nb: two\n".to_owned(), false),
            (
                "sops key without ciphertext",
                "sops:\n    enabled: true\n".to_owned(),
                false,
            ),
            ("ciphertext without metadata", format!("a: {MAC}\n"), false),
            ("nested sops key", format!("a:\n  sops: {MAC}\n"), false),
        ];
        for (name, text, expected) in cases {
            assert_eq!(looks_encrypted(&text), expected, "{name}");
        }
    }

    #[test]
    fn the_title_button_follows_the_focused_editor() {
        let host = granted();
        let focused = [Event::EditorFocused(Some(PATH.into()))];

        host.open_editor(
            PATH,
            "yaml",
            &format!("a: {MAC}\nsops:\n    mac: {MAC}\n"),
            &[],
        );
        Main.handle_events(&focused, &host.invocation());
        assert_eq!(
            host.context_keys().get(ENCRYPTED_KEY),
            Some(&ContextValue::Flag(true))
        );

        host.open_editor("/project/plain.yaml", "yaml", "a: one\n", &[]);
        Main.handle_events(&focused, &host.invocation());
        assert_eq!(
            host.context_keys().get(ENCRYPTED_KEY),
            Some(&ContextValue::Flag(false))
        );
    }

    #[test]
    fn opening_links_a_session_without_decrypting() {
        let host = granted();
        host.on_process(SOPS, |_, _| ok("a: one\n"));

        let first = open(&host);
        let second = open(&host);

        assert!(host.process_runs().is_empty());
        assert_ne!(first, second);
    }

    #[test]
    fn falls_back_to_the_active_editor() {
        let host = granted();
        host.open_editor(PATH, "yaml", "sops: {}\n", &[]);

        Main.run_command("edit", &host.invocation(), None).unwrap();

        assert!(host.storage().values().any(|v| v == PATH));
    }

    #[test]
    fn load_decrypts_and_unlocks_the_tab() {
        let host = granted();
        host.on_process(SOPS, |_, _| ok("a: one\n"));
        let key = open(&host);

        let reply = answer(&action(&key, LOAD_ACTION, ""), &host.invocation());

        assert_eq!(host.process_runs()[0].args, ["decrypt", PATH]);
        assert_eq!(reply.content.as_deref(), Some("a: one\n"));
        assert_eq!(reply.read_only, Some(false));
        assert_eq!(reply.error, None);
    }

    #[test]
    fn a_load_failure_reports_sops_stderr_and_stays_locked() {
        let host = granted();
        host.on_process(SOPS, |_, _| failed(203, "sops metadata not found\n"));
        let key = open(&host);

        let reply = answer(&action(&key, LOAD_ACTION, ""), &host.invocation());

        assert_eq!(reply.error.as_deref(), Some("sops metadata not found"));
        assert_eq!(reply.content, None);
        assert_eq!(reply.read_only, None);
    }

    #[test]
    fn save_pipes_the_tab_text_into_sops_edit() {
        for (exit, status) in [(0, "Encrypted and saved"), (SOPS_UNCHANGED, "No changes")] {
            let host = granted();
            host.on_process(SOPS, move |_, stdin| {
                assert_eq!(stdin, Some("a: two\n"));
                failed(exit, "")
            });
            let key = open(&host);

            let reply = answer(&action(&key, SAVE_ACTION, "a: two\n"), &host.invocation());

            let run = &host.process_runs()[0];
            assert_eq!(run.args, ["edit", PATH]);
            assert_eq!(
                run.env,
                [("SOPS_EDITOR".to_owned(), STDIN_EDITOR.to_owned())]
            );
            assert_eq!(reply.saved, Some(true), "exit {exit}");
            assert_eq!(reply.status.as_deref(), Some(status));
        }
    }

    #[test]
    fn a_save_failure_leaves_the_tab_unsaved() {
        let host = granted();
        host.on_process(SOPS, |_, _| {
            failed(1, "yaml: bad\nCould not run editor: exit status 1\n")
        });
        let key = open(&host);

        let reply = answer(&action(&key, SAVE_ACTION, "a: [\n"), &host.invocation());

        assert_eq!(reply.saved, None);
        assert_eq!(reply.error.as_deref(), Some("yaml: bad"));
    }

    #[test]
    fn an_empty_document_is_not_sent_to_sops() {
        let host = granted();
        let key = open(&host);

        let reply = answer(&action(&key, SAVE_ACTION, ""), &host.invocation());

        assert!(host.process_runs().is_empty());
        assert!(reply.error.is_some());
    }

    #[test]
    fn closing_forgets_the_session() {
        let host = granted();
        let key = open(&host);

        let reply = answer(&action(&key, CLOSE_ACTION, ""), &host.invocation());

        assert_eq!(reply.saved, Some(true));
        assert!(!host.storage().contains_key(&key));
        let reply = answer(&action(&key, LOAD_ACTION, ""), &host.invocation());
        assert!(reply.error.is_some());
    }

    #[test]
    fn tab_actions_arrive_as_events() {
        let host = granted();
        host.on_process(SOPS, |_, _| ok("a: one\n"));
        let key = open(&host);
        let event = Event::Other {
            kind: "content-tab-action".into(),
            data: format!(r#"{{"requestId":"r1","key":"{key}","action":"load","content":""}}"#),
        };

        Main.handle_events(&[event], &host.invocation());

        assert_eq!(host.process_runs()[0].args, ["decrypt", PATH]);
    }

    #[test]
    fn the_editor_retry_line_is_dropped_from_errors() {
        let out = failed(
            1,
            "yaml: line 1: did not find expected ']'\nCould not run editor: exit status 1\n",
        )
        .unwrap();
        assert_eq!(
            sops_failure(&out),
            "yaml: line 1: did not find expected ']'"
        );
    }
}
