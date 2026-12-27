# Run in the VM by `wrap desktop`, as the leader of its own process session so
# that stopping it takes every app with it.
set -eu
relay_dir=/opt/wland/v0.1.0-261208-e72f4c9
export XDG_RUNTIME_DIR="/tmp/wrap-wland-$(id -u)"
export WAYLAND_DISPLAY=wayland-0
unset DISPLAY
mkdir -p -m 0700 "$XDG_RUNTIME_DIR"
echo $$ >"$XDG_RUNTIME_DIR/session.pid"
rm -f "$XDG_RUNTIME_DIR"/wayland-0*
mkdir -p "$HOME/Downloads"

# Secret hosts are intercepted with the VM's own CA, which Chromium only
# trusts from its NSS store.
db="$HOME/.pki/nssdb"
mkdir -p "$db"
[ -f "$db/cert9.db" ] || certutil -d "sql:$db" -N --empty-password
if [ -r /.msb/tls/ca.pem ]; then
  certutil -d "sql:$db" -D -n wrap-vm-ca >/dev/null 2>&1 || true
  certutil -d "sql:$db" -A -t C,, -n wrap-vm-ca -i /.msb/tls/ca.pem
fi

"$relay_dir/wlandr" --host 127.0.0.1 --port "$1" --profile session \
  --display wayland-0 --xwayland off --web-root "$relay_dir/web" \
  >"$XDG_RUNTIME_DIR/relay.log" 2>&1 &
relay=$!
i=0
until [ -S "$XDG_RUNTIME_DIR/wayland-0" ]; do
  i=$((i + 1))
  if [ "$i" -gt 100 ] || ! kill -0 "$relay" 2>/dev/null; then
    cat "$XDG_RUNTIME_DIR/relay.log" >&2
    exit 1
  fi
  sleep 0.1
done

# The terminal comes back when closed: it is how to start anything else.
dbus-run-session -- sh -c '
  thunar "$HOME/Downloads" >/dev/null 2>&1 &
  chromium --ozone-platform=wayland --no-first-run --no-default-browser-check \
    --password-store=basic --disable-gpu --disable-dev-shm-usage >/dev/null 2>&1 &
  while :; do foot >/dev/null 2>&1; sleep 1; done
' &
echo wrap-desktop-ready
wait "$relay" || true
pkill -TERM -s $$ || true
