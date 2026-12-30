# fish completion for outbox

# The words typed so far, without `--config` and its value.
function __outbox_words
    set -l skip 0
    for word in (commandline -xpc)[2..]
        if test $skip = 1
            set skip 0
        else if test "$word" = --config
            set skip 1
        else if not string match -q -- '--config=*' "$word"
            echo -- $word
        end
    end
end

function __outbox_first
    test (count (__outbox_words)) = 0
end

function __outbox_wants_repos
    set -l words (__outbox_words)
    test (count $words) -gt 0; and contains -- $words[1] push pull
end

function __outbox_repos
    set -l config
    set -l take 0
    for word in (commandline -xpc)[2..]
        if test $take = 1
            set config --config $word
            set take 0
        else if test "$word" = --config
            set take 1
        else if string match -q -- '--config=*' "$word"
            set config $word
        end
    end
    command outbox $config __names 2>/dev/null
end

complete -c outbox -f
complete -c outbox -l config -r -F -d 'Config file'
complete -c outbox -n __outbox_first -a push -d 'List commits, ask, then push'
complete -c outbox -n __outbox_first -a pull -d 'Fast-forward from the remote'
complete -c outbox -n __outbox_first -a status -d 'Print the table'
complete -c outbox -n __outbox_first -a summary -d 'One line, or nothing'
complete -c outbox -n __outbox_first -a completions -d 'Print a completion script'
complete -c outbox -n '__fish_seen_subcommand_from status' -l fetch -d 'Fetch first'
complete -c outbox -n '__fish_seen_subcommand_from completions' -a 'bash fish zsh'
complete -c outbox -n __outbox_wants_repos -a '(__outbox_repos)' -d Repo
