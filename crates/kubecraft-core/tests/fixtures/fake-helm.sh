#!/bin/sh
# Stands in for Helm in the tests of kubecraft-core. Everything it reads and writes is in the
# folder of the kubeconfig: `calls` gets one argument per line, `<command>.sh` runs first,
# `<command>.err` makes it fail and `<command>.out` is the answer.
dir=$(dirname "$KUBECONFIG")
name=$1
[ "$1" = get ] && name="get-$2"
for argument; do
    case $argument in
        --dry-run=*) name=preview ;;
        --values=*)
            values=${argument#--values=}
            printf '%s' "$values" > "$dir/values-path"
            ls -l "$values" | cut -c1-10 > "$dir/values-mode"
            cat "$values" > "$dir/values"
            ;;
    esac
done
{ printf '%s\n' "$@"; echo; } >> "$dir/calls"
[ -f "$dir/$name.sh" ] && . "$dir/$name.sh"
if [ -f "$dir/$name.err" ]; then
    cat "$dir/$name.err" >&2
    exit 1
fi
[ -f "$dir/$name.out" ] && cat "$dir/$name.out"
exit 0
