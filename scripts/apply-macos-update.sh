#!/bin/sh
# shellcheck disable=SC2016
# Called with the old PID (or 0), a verified staged app, the installation path
# and one of user/admin/sudo. The relaunch always runs as the desktop user.
# Child shell snippets intentionally expand positional arguments in the child.
set -eu
old=$1
staged=$2
target=$3
mode=$4
id=$(/usr/bin/uuidgen)
work=${staged%/*}
# Foundation uses the desktop user's temporary directory, even when the
# shell running an update has a private TMPDIR.
app_tmp=$(/usr/bin/getconf DARWIN_USER_TEMP_DIR)
marker="${app_tmp%/}/fleetstats-ready-$id"
backup="$target.previous-$id"
next="$target.incoming-$id"
case "$target" in /*.app) ;; *) exit 2 ;; esac
[ -d "$target" ] && [ -d "$staged" ] || exit 1

# Only the in-app updater owns a fleetstats-update-* staging directory.
# The command-line installer manages its own temporary directory.
case "${work##*/}" in
  fleetstats-update-?*) trap '/bin/rm -rf "$work"' EXIT ;;
esac

# A damaged installation can be replaced, but should not be relaunched.
reopen_previous() {
  if [ -d "$target" ] && /usr/bin/codesign --verify --deep --strict "$target"; then
    /usr/bin/open "$target"
  fi
}

# Pass paths as arguments through both shells, including installations with
# spaces or apostrophes. Never run a user-editable script file as root.
run_swap() {
  case "$mode" in
    user) /bin/sh -ec "$1" swap "$target" "$staged" "$backup" "$next" ;;
    sudo) sudo /bin/sh -ec "$1" swap "$target" "$staged" "$backup" "$next" ;;
    admin)
      /usr/bin/osascript - "$1" "$target" "$staged" "$backup" "$next" <<'APPLESCRIPT'
on run argv
    set cmd to "/bin/sh -ec " & quoted form of (item 1 of argv) & " swap"
    repeat with arg in items 2 thru -1 of argv
        set cmd to cmd & " " & quoted form of arg
    end repeat
    do shell script cmd with administrator privileges
end run
APPLESCRIPT
      ;;
    *) exit 2 ;;
  esac
}

if [ "$old" != 0 ]; then
  while kill -0 "$old" 2>/dev/null; do sleep 0.2; done
fi
# Copy to the destination filesystem first. Both renames are local, and an
# interrupted copy leaves the existing installation in place.
if ! run_swap '
  if ! /usr/bin/ditto "$2" "$4" || ! /usr/bin/codesign --verify --deep --strict "$4"; then
    /bin/rm -rf "$4"
    exit 1
  fi
  /bin/mv "$1" "$3"
  if ! /bin/mv "$4" "$1"; then
    /bin/mv "$3" "$1"
    /bin/rm -rf "$4"
    exit 1
  fi
'; then
  reopen_previous
  exit 1
fi

if /usr/bin/open -n "$target" --args --fleetstats-update-id "$id"; then
  remaining=100
  while [ "$remaining" -gt 0 ]; do
    if [ -f "$marker" ]; then
      /bin/rm -f "$marker"
      # Cancelling elevated backup cleanup cannot undo a healthy launch.
      run_swap '/bin/rm -rf "$3"' || echo "Previous app retained at $backup" >&2
      exit 0
    fi
    sleep 0.2
    remaining=$((remaining - 1))
  done
  # Only the attempted replacement has this per-launch UUID.
  /usr/bin/pkill -TERM -f " --fleetstats-update-id $id$" 2>/dev/null || true
fi

echo "FleetStats did not finish launching. Restoring the previous version." >&2
run_swap '
  /bin/mv "$1" "$4"
  if ! /bin/mv "$3" "$1"; then
    /bin/mv "$4" "$1"
    exit 1
  fi
  /bin/rm -rf "$4"
'
reopen_previous
exit 1
