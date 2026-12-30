#compdef outbox
# zsh completion for outbox

_outbox_repos() {
    local -a repos
    repos=(${(f)"$(command outbox $config __names 2>/dev/null)"})
    # A colon would start the description, so it needs a backslash, as does a
    # backslash.
    repos=(${${repos//\\/\\\\}//:/\\:})
    repos=(${^repos}:Repo)
    _describe -t repos repo repos
}

_outbox() {
    local word command take
    local -a config specs

    # The words before the cursor, without `--config` and its value. `(Q)` takes
    # the quotes off and expands nothing.
    for word in "${(@)words[2,CURRENT-1]}"; do
        if [[ -n $take ]]; then
            [[ $word == \~/* ]] && word=${(q)HOME}${word#\~}
            config=(--config=${(Q)word})
            take=
        elif [[ ${(Q)word} == --config ]]; then
            take=1
        elif [[ ${(Q)word} == --config=* ]]; then
            config=(${(Q)word})
        elif [[ -z $command ]]; then
            command=${(Q)word}
        fi
    done

    specs=('--config=[Config file]:config file:_files')
    case $command in
        '')
            specs+=('1:command:((
                push\:"List commits, ask, then push"
                pull\:"Fast-forward from the remote"
                status\:"Print the table"
                summary\:"One line, or nothing"
                completions\:"Print a completion script"
            ))')
            ;;
        push | pull) specs+=('*:repo:_outbox_repos') ;;
        # Options are offered only after words that the specs allow. An empty
        # list, `()`, allows a word and offers nothing for it.
        status) specs+=('--fetch[Fetch first]' '*: :()') ;;
        completions) specs+=('1: :()' '2:shell:(bash fish zsh)') ;;
        *) specs+=('*: :()') ;;
    esac
    _arguments $specs
}

# Loaded from a folder in `fpath`, this whole file is the first call of `_outbox`.
if [[ $funcstack[1] == _outbox ]]; then
    _outbox "$@"
else
    compdef _outbox outbox
fi
