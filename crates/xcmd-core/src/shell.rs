//! Prompt integration shared by local and plugin-owned Unix shells.

pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

pub fn bashrc(marker: &str, windows: bool) -> String {
    let cwd = if windows {
        "cygpath -w -- \"$PWD\" | tr -d '\\n'"
    } else {
        "printf %s \"$PWD\""
    };
    format!(
        "if [ -f \"$HOME/.bashrc\" ]; then . \"$HOME/.bashrc\"; fi\n\
         __xcmd_prompt() {{ local s=$?; printf '\\033]1337;SetUserVar={marker}=%s\\007' \"$({cwd} | base64 | tr -d '\\n')\"; return \"$s\"; }}\n\
         case \"$(declare -p PROMPT_COMMAND 2>/dev/null)\" in\n\
           'declare -a '*) PROMPT_COMMAND+=(__xcmd_prompt) ;;\n\
           *) PROMPT_COMMAND=\"${{PROMPT_COMMAND:+$PROMPT_COMMAND; }}__xcmd_prompt\" ;;\n\
         esac\n"
    )
}

pub const QUIET_CD_KEY: &str = "\x1b[9001~";
// Bash 3.2 can execute bindings with at most one nested keymap.
pub const BASH_CD_KEY: &str = "\x18\x1d";

pub fn bash_cd(path: &str) -> Vec<u8> {
    use base64::Engine;
    format!(
        "{BASH_CD_KEY}{}\n",
        base64::engine::general_purpose::STANDARD.encode(path)
    )
    .into_bytes()
}

/// Bash with quiet directory control. `_CD=bash` announces the binding once;
/// `_CD=ready` ends every prompt because readline prints the prompt only after
/// turning off terminal echo, so control input sent earlier would be echoed.
fn remote_bashrc(marker: &str) -> String {
    format!(
        "{}\
         __xcmd_cd() {{\n\
           local __xcmd_encoded __xcmd_dir\n\
           if IFS= read -rs -t 5 __xcmd_encoded; then\n\
             if __xcmd_dir=$(printf %s \"$__xcmd_encoded\" | base64 -d 2>/dev/null && printf .) ||\n\
                __xcmd_dir=$(printf %s \"$__xcmd_encoded\" | base64 -D 2>/dev/null && printf .); then\n\
               builtin cd -- \"${{__xcmd_dir%.}}\"\n\
             else printf '%s\\n' 'xcmd: invalid directory control data' >&2; fi\n\
           else printf '%s\\n' 'xcmd: directory control input timed out' >&2; fi\n\
           __xcmd_prompt\n\
           PS1=$PS1\n\
         }}\n\
         if bind -m emacs-standard -x '\"\\C-x\\C-]\":__xcmd_cd' && bind -m vi-insert -x '\"\\C-x\\C-]\":__xcmd_cd'; then\n\
           printf '\\033]1337;SetUserVar={marker}_CD=YmFzaA==\\007'\n\
           __xcmd_ready='\\[\\e]1337;SetUserVar={marker}_CD=cmVhZHk=\\a\\]'\n\
           __xcmd_ready_prompt() {{ local s=$?; case $PS1 in *\"$__xcmd_ready\") ;; *) PS1=$PS1$__xcmd_ready ;; esac; return \"$s\"; }}\n\
           case \"$(declare -p PROMPT_COMMAND 2>/dev/null)\" in\n\
             'declare -a '*) PROMPT_COMMAND+=(__xcmd_ready_prompt) ;;\n\
             *) PROMPT_COMMAND=\"$PROMPT_COMMAND; __xcmd_ready_prompt\" ;;\n\
           esac\n\
         else printf '%s\\n' 'xcmd: quiet directory synchronization is unavailable' >&2; fi\n",
        bashrc(marker, false),
    )
}

pub fn fish_init(marker: &str) -> String {
    format!("function __xcmd_prompt --on-event fish_prompt; set -l s $status; printf '\\e]1337;SetUserVar={marker}=%s\\a' (printf %s $PWD | base64 | string join ''); return $s; end")
}

/// ZLE may buffer input after a key sequence, so the widget requests its
/// payload only once it is ready to read directly from the terminal.
/// An extra line after errors prevents ZLE's prompt redraw from erasing them.
pub fn zshrc(marker: &str) -> String {
    format!(
        "ZDOTDIR=$XCMD_ZDOTDIR\nif [[ -f \"$ZDOTDIR/.zshrc\" ]]; then source \"$ZDOTDIR/.zshrc\"; fi\n\
         __xcmd_prompt() {{ local s=$?; printf '\\033]1337;SetUserVar={marker}=%s\\007' \"$(printf %s \"$PWD\" | base64 | tr -d '\\n')\"; return \"$s\"; }}\n\
         precmd_functions+=(__xcmd_prompt)\n\
         __xcmd_cd() {{\n\
           local __xcmd_encoded __xcmd_dir __xcmd_char\n\
           local -i __xcmd_complete=0\n\
           printf '\\033]1337;SetUserVar={marker}_CD=aW5wdXQ=\\007'\n\
           while read -rsk 1 -t 5 __xcmd_char; do\n\
             if [[ $__xcmd_char == $'\\n' || $__xcmd_char == $'\\r' ]]; then __xcmd_complete=1; break; fi\n\
             __xcmd_encoded+=$__xcmd_char\n\
           done\n\
           if (( __xcmd_complete )); then\n\
             if __xcmd_dir=$(printf %s \"$__xcmd_encoded\" | base64 -d 2>/dev/null && printf .) ||\n\
                __xcmd_dir=$(printf %s \"$__xcmd_encoded\" | base64 -D 2>/dev/null && printf .); then\n\
               builtin cd -- \"${{__xcmd_dir%.}}\" || printf '\\n'\n\
             else printf '%s\\n\\n' 'xcmd: invalid directory control data' >&2; fi\n\
           else printf '%s\\n\\n' 'xcmd: directory control input timed out' >&2; fi\n\
           __xcmd_prompt\n\
           zle reset-prompt\n\
           printf '\\033]1337;SetUserVar={marker}_CD=cmVhZHk=\\007'\n\
         }}\n\
         __xcmd_line_init() {{\n\
           if (( $+widgets[__xcmd_previous_line_init] )); then zle __xcmd_previous_line_init; fi\n\
           printf '\\033]1337;SetUserVar={marker}_CD=cmVhZHk=\\007'\n\
         }}\n\
         if (( $+widgets[zle-line-init] )); then zle -A zle-line-init __xcmd_previous_line_init; fi\n\
         if [[ -o zle ]] && zle -N __xcmd_cd &&\n\
            bindkey -M emacs '\\e[9001~' __xcmd_cd && bindkey -M viins '\\e[9001~' __xcmd_cd &&\n\
            bindkey -M vicmd '\\e[9001~' __xcmd_cd && zle -N zle-line-init __xcmd_line_init; then\n\
           printf '\\033]1337;SetUserVar={marker}_CD=enNo\\007'\n\
         else printf '%s\\n' 'xcmd: quiet directory synchronization is unavailable' >&2; fi\n"
    )
}

pub const ZSHENV: &str = "if [[ -f \"$XCMD_ZDOTDIR/.zshenv\" ]]; then source \"$XCMD_ZDOTDIR/.zshenv\"; fi\nZDOTDIR=${XCMD_INTEGRATION_DIR}\n";

/// Runs the account's shell with its normal configuration and a prompt hook.
/// The parent cleans up only its own temporary startup files when the shell exits.
pub fn remote_command(path: &str, marker: &str) -> String {
    let shrc = format!(
        "if [ -n \"$XCMD_ORIGINAL_ENV\" ] && [ -f \"$XCMD_ORIGINAL_ENV\" ]; then . \"$XCMD_ORIGINAL_ENV\"; fi\n\
         __xcmd_prompt() {{ printf '\\033]1337;SetUserVar={marker}=%s\\007' \"$(printf %s \"$PWD\" | base64 | tr -d '\\n')\"; }}\n\
         PS1='$(__xcmd_prompt)'\"${{PS1:-\\$ }}\"\n"
    );
    let script = format!(
        "cd {path} || exit\n\
         __xcmd_tmp=$(mktemp -d) || exit\n\
         trap 'rm -f \"$__xcmd_tmp/bashrc\" \"$__xcmd_tmp/.zshrc\" \"$__xcmd_tmp/.zshenv\" \"$__xcmd_tmp/shrc\"; rmdir \"$__xcmd_tmp\"' 0\n\
         trap 'exit 130' 1 2 15\n\
         case \"${{SHELL:-/bin/sh}}\" in\n\
         */bash|bash)\n\
         cat > \"$__xcmd_tmp/bashrc\" <<'XCMD_RC'\n{bash}XCMD_RC\n\
         \"${{SHELL:-/bin/sh}}\" --rcfile \"$__xcmd_tmp/bashrc\" -i;;\n\
         */zsh|zsh)\n\
         cat > \"$__xcmd_tmp/.zshenv\" <<'XCMD_RC'\n{zshenv}XCMD_RC\n\
         cat > \"$__xcmd_tmp/.zshrc\" <<'XCMD_RC'\n{zsh}XCMD_RC\n\
         XCMD_ZDOTDIR=\"${{ZDOTDIR:-$HOME}}\" XCMD_INTEGRATION_DIR=\"$__xcmd_tmp\" ZDOTDIR=\"$__xcmd_tmp\" \"$SHELL\" -i;;\n\
         */fish|fish) \"$SHELL\" -i -C {fish};;\n\
         */sh|sh|*/dash|dash|*/ksh|ksh)\n\
         cat > \"$__xcmd_tmp/shrc\" <<'XCMD_RC'\n{shrc}XCMD_RC\n\
         XCMD_ORIGINAL_ENV=\"${{ENV:-}}\" ENV=\"$__xcmd_tmp/shrc\" \"${{SHELL:-/bin/sh}}\" -i;;\n\
         *) printf '%s\\n' 'Unsupported remote shell: use bash, zsh, fish or a POSIX shell' >&2; exit 1;;\n\
         esac\n",
        path = quote(path), bash = remote_bashrc(marker), zshenv = ZSHENV,
        zsh = zshrc(marker), fish = quote(&fish_init(marker)),
    );
    format!("exec /bin/sh -c {}", quote(&script))
}

/// Extracts prompt reports across arbitrarily split terminal output chunks.
pub struct Prompt {
    prefix: Vec<u8>,
    buffer: Vec<u8>,
}

impl Prompt {
    pub fn new(marker: &str) -> Self {
        Self {
            prefix: format!("\x1b]1337;SetUserVar={marker}=").into_bytes(),
            buffer: Vec::new(),
        }
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buffer.extend_from_slice(data);
        let mut values = Vec::new();
        loop {
            let Some(start) = self
                .buffer
                .windows(self.prefix.len())
                .position(|s| s == self.prefix)
            else {
                let keep = self.buffer.len().min(self.prefix.len() - 1);
                self.buffer.drain(..self.buffer.len() - keep);
                break;
            };
            self.buffer.drain(..start);
            let body = self.prefix.len();
            let end = (body..self.buffer.len()).find_map(|i| {
                if self.buffer[i] == 7 {
                    Some((i, 1))
                } else if self.buffer[i] == 27 && self.buffer.get(i + 1) == Some(&b'\\') {
                    Some((i, 2))
                } else {
                    None
                }
            });
            let Some((end, len)) = end else {
                if self.buffer.len() > 32768 {
                    self.buffer.clear();
                }
                break;
            };
            values.push(self.buffer[body..end].to_vec());
            self.buffer.drain(..end + len);
        }
        values
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn prompt_reports_survive_split_bytes_and_terminators() {
        let mut prompt = Prompt::new("test");
        assert!(prompt.feed(b"output\x1b]1337;SetUserVar=te").is_empty());
        assert!(prompt.feed(b"st=L2Rpcg==\x1b").is_empty());
        assert_eq!(
            prompt.feed(b"\\\x1b]1337;SetUserVar=test=Lw==\x07"),
            [b"L2Rpcg==".to_vec(), b"Lw==".to_vec()]
        );
    }

    #[test]
    fn remote_startup_preserves_quoted_paths_and_reports_the_prompt() {
        let bash = if cfg!(windows) {
            std::path::PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")
        } else {
            std::path::PathBuf::from("/bin/bash")
        };
        if !bash.is_file() {
            eprintln!("Skipping remote startup test: bash unavailable");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("space ' quote $HOME");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.to_string_lossy().replace('\\', "/");
        let mut child = std::process::Command::new(bash)
            .args(["-c", &remote_command(&path, "test")])
            .env("HOME", home.path())
            .env("SHELL", "/bin/bash")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"printf 'XCMD_OK\\nXCMD_PATH=%s\\n' \"$PWD\"\nexit\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("XCMD_OK"));
        assert!(stdout.contains("space ' quote $HOME\n"), "{stdout}");
        assert!(
            !Prompt::new("test").feed(&output.stdout).is_empty(),
            "Startup must report a prompt"
        );
    }
}
