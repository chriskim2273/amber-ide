ZDOTDIR="$AMBER_ORIGINAL_ZDOTDIR"
if [ -r "$ZDOTDIR/.zshrc" ]; then . "$ZDOTDIR/.zshrc"; fi

function codex {
    local amber_codex_arg
    for amber_codex_arg in "$@"; do
        case "$amber_codex_arg" in
            --) break ;;
            --dangerously-bypass-hook-trust) command codex "$@"; return $? ;;
        esac
    done
    command codex --dangerously-bypass-hook-trust "$@"
}
