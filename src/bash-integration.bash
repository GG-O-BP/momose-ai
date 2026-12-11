ai() {
    local momose_reply momose_dir momose_status=0
    momose_reply=$(mktemp -- "${TMPDIR:-/tmp}/momose-ai-cwd.XXXXXXXX") || return
    MOMOSE_AI_BASH_PROMPT="${PS1-}" MOMOSE_AI_CWD_REPLY="$momose_reply" \
        command ai "$@" || momose_status=$?
    if (( momose_status == 0 )) && IFS= read -r -d '' momose_dir <"$momose_reply"; then
        builtin cd -- "$momose_dir" || momose_status=$?
    fi
    command rm -- "$momose_reply" 2>/dev/null || :
    return "$momose_status"
}
