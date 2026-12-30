# bash completion for outbox
#
# This also has to work in bash 3.2, which macOS comes with, and without the
# bash-completion package.

# Split the start of a command line as bash does, but expand nothing in it
# except a leading `~/`. Sets the caller's `word` to the last word, `words` to
# those before it, `quote` to the quote left open at the end, and `home` if the
# last word began with `~/`.
_outbox_split() {
    local line=$1 i char started=
    words=() word='' quote='' home=''
    for ((i = 0; i < ${#line}; i++)); do
        char=${line:i:1}
        case $quote:$char in
            "':'" | '":"') quote='' ;;
            "':"*) word+=$char ;;
            *:\\)
                i=$((i + 1))
                char=${line:i:1}
                # Between double quotes, only these lose the backslash.
                [[ $quote && $char != [\"\$\`\\] ]] && word+=\\
                word+=$char
                started=1
                ;;
            '":'*) word+=$char ;;
            :[\'\"])
                quote=$char
                started=1
                ;;
            :[[:space:]])
                [[ $started ]] && words+=("$word")
                word='' started='' home=''
                ;;
            *)
                if [[ ! $started && ${line:i:2} == '~/' ]]; then
                    word=${HOME-}
                    home=1
                else
                    word+=$char
                fi
                started=1
                ;;
        esac
    done
}

# Set `REPLY` to the text to insert for this name, inside the quote `quote`.
_outbox_quote() {
    local i char
    REPLY=''
    for ((i = 0; i < ${#1}; i++)); do
        char=${1:i:1}
        case $quote:$char in
            "':'") REPLY+="'\\''" ;;
            "':"*) REPLY+=$char ;;
            # Bash looks for its history even between double quotes.
            '":!') REPLY+='"\!"' ;;
            '":'[\"\$\`\\]) REPLY+=\\$char ;;
            '":'*) REPLY+=$char ;;
            :[[:space:]\|\&\;\<\>\(\)\$\`\\\"\'*?\[\]{}~#!^]) REPLY+=\\$char ;;
            *) REPLY+=$char ;;
        esac
    done
}

_outbox() {
    local line words word quote home head head_quote before
    local command='' config='' take='' files='' flag='' path name REPLY
    local offers=()
    COMPREPLY=()

    line=${COMP_LINE:0:COMP_POINT}
    if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] < 403)); then
        # COMP_POINT counted bytes until bash 4.3.
        line=$(LC_ALL=C; printf %s "${COMP_LINE:0:COMP_POINT}")
    fi
    # Bash replaces only `$2`, which starts after the last `=`, `:` or open quote.
    # What the word has before that must not be inserted again.
    [[ $line == *"$2" ]] || return 0
    _outbox_split "${line%"$2"}"
    head=$word head_quote=$quote
    _outbox_split "$line"
    quote=$head_quote

    for before in ${words[@]+"${words[@]:1}"}; do
        if [[ $take ]]; then
            config=--config=$before
            take=''
        elif [[ $before == --config ]]; then
            take=1
        elif [[ $before == --config=* ]]; then
            config=$before
        elif [[ ! $command ]]; then
            command=$before
        fi
    done

    if [[ $take ]]; then
        files=1
    elif [[ $word == --config=* ]]; then
        files=1 flag=--config=
    elif [[ $word == -* ]]; then
        offers=(--config)
        [[ $command == status ]] && offers+=(--fetch)
    else
        case $command in
            '') offers=(push pull status summary completions) ;;
            completions) offers=(bash fish zsh) ;;
            push | pull)
                while IFS= read -r name; do
                    offers+=("$name")
                done < <(command outbox ${config:+"$config"} __names 2>/dev/null)
                ;;
        esac
    fi

    if [[ $files ]]; then
        path=${word#"$flag"}
        while IFS= read -r -d '' name; do
            [[ -d $name ]] && name+=/
            [[ -e $name || -L $name ]] && offers+=("$flag$name")
        done < <(shopt -u failglob; set +f; printf '%s\0' "$path"*)
    fi

    for name in ${offers[@]+"${offers[@]}"}; do
        [[ $name == "$word"* ]] || continue
        if [[ $home && ! $head ]]; then
            _outbox_quote "${name:${#HOME}}"
            REPLY=\~$REPLY
        else
            _outbox_quote "${name:${#head}}"
        fi
        COMPREPLY+=("$REPLY")
    done
    # Bash puts a space after a single match, and 3.2 cannot turn that off just
    # for a folder. With a second match it stops at the slash.
    if [[ $files && ${#COMPREPLY[@]} == 1 && ${COMPREPLY[0]} == */ ]]; then
        COMPREPLY+=("${COMPREPLY[0]}/")
    fi
}

complete -F _outbox outbox
