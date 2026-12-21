# SOPS for OpenIDEA

Edit [SOPS](https://github.com/getsops/sops)-encrypted files as plaintext in
[OpenIDEA](https://github.com/l0ng-ai/openidea). Saving re-encrypts the file in place.

- When the focused file is SOPS-encrypted, an unlock button appears in the editor
  tab bar's actions area, and **SOPS: Edit Decrypted** appears in the editor's
  right-click menu. The command is always available from Find Action.
- The decrypted document opens in its own tab, titled `<file> (decrypted)`.
- Saving that tab (Cmd/Ctrl+S or **Encrypt & Save**) re-encrypts it into the
  original file. Unchanged values keep their ciphertext, so git diffs stay small.
- YAML, JSON, dotenv and INI files are detected.

macOS and Linux only: saving needs `sh`.

## Install

1. Install `sops` 3.8 or later and make sure it is on your login-shell `PATH`, with
   keys set up as for the command line.
2. Download the `.oiplugin` file from the latest
   [release](https://github.com/delputnam/openidea-sops/releases).
3. In OpenIDEA: **Settings › Plugins**, open the gear menu, choose
   **Install Plugin from Package File…** and pick the file.
4. Approve the permissions. The package is unsigned, so OpenIDEA shows a warning.
5. Open a SOPS-encrypted file in a trusted project and click the unlock button.

## Permissions

| Capability | Why |
| --- | --- |
| `process:sops` | Runs your local `sops` binary to decrypt a file and to re-encrypt it on save. OpenIDEA rates this high risk: it is equivalent to running code on your machine. |
| `editor.read` | Reads the focused file to find its path and check whether it is SOPS-encrypted. |
| `events` | Follows which file is focused, to show the button on encrypted files. |
| `storage` | Remembers which encrypted file each decrypted tab belongs to (file paths only). |

## Where the plaintext lives

- **Open:** the tab opens empty and locked; OpenIDEA then asks the plugin for the
  text, which is `sops decrypt <file>` read from stdout. No file is written.
- **Edit:** the plaintext is in the tab's memory only. The tab is a document
  session (`[contributes.documentSessions]`), which OpenIDEA leaves out of session
  restore and recently closed tabs. An ordinary content tab's text is written into
  the IDE's saved editor session on disk, which is why the plugin does not use one.
- **Save:** the tab's text is piped into `sops edit <file>` with `SOPS_EDITOR` set
  to a small `sh` shim that copies stdin over sops's own temp file. That temp file
  is created and removed by sops, as when you edit from the terminal.

## Caveats

- `SOPS_EDITOR` must not already be set in your environment: plugins can add
  variables but not replace them, so the save fails with an error naming it.
- A save overwrites whatever is in the file at that moment; changes made to the
  encrypted file after the tab was opened are not merged.
- Binary SOPS files and documents over about 1 MiB cannot be shown in a tab.
- The button and menu entry follow focus changes, so a file already focused when
  the IDE starts gets them only after you switch tabs or save.
- There is no Project tree or tab right-click entry: menu conditions there can
  only match a file's path or name, not its contents.
- A tab left open when the IDE quits is not restored, and its path record stays
  in the plugin's storage.
- The plugin API is a preview; an OpenIDEA update could change it.

## Develop

Needs Rust with the `wasm32-wasip2` target and the `openidea-plugin` tool:

```sh
cargo install --locked --git https://github.com/l0ng-ai/openidea ide-host --bin openidea-plugin
```

```sh
cargo test               # logic, against the SDK's mock host
openidea-plugin build    # → dist/plugin.wasm, validated like an install
openidea-plugin link     # load this folder in the IDE (Settings › Plugins)
openidea-plugin pack     # → <id>-<version>.oiplugin
```

Built against OpenIDEA 0.1.62 (plugin API 1.24 or later).

## License

MIT. See [LICENSE](LICENSE).
