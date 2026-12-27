#!/usr/bin/env bash
set -euo pipefail
[[ $EUID == 0 ]] || { echo 'Run this installer as root.' >&2; exit 1; }
package_dir=$(cd "$(dirname "$0")" && pwd)
config_source=""
allow_journal=0
allow_restart_services=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --allow-journal)
      allow_journal=1
      shift
      ;;
    --allow-restart-services)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo 'Option --allow-restart-services requires a comma-separated list of systemd unit names.' >&2
        exit 1
      fi
      allow_restart_services="$2"
      shift 2
      ;;
    --allow-restart-services=*)
      allow_restart_services="${1#*=}"
      if [[ -z "$allow_restart_services" ]]; then
        echo 'Option --allow-restart-services requires a comma-separated list of systemd unit names.' >&2
        exit 1
      fi
      shift
      ;;
    -h|--help)
      echo 'Usage: install-remoteops-agent.sh [CONFIG_JSON] [--allow-journal] [--allow-restart-services svc1,svc2,...]'
      exit 0
      ;;
    --*)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
    *)
      if [[ -n "$config_source" ]]; then
        echo "Unexpected extra argument: $1" >&2
        exit 1
      fi
      config_source="$1"
      shift
      ;;
  esac
done

polkit_rule_content=""
if [[ -n "$allow_restart_services" ]]; then
  polkit_rule_content=$(python3 - "$allow_restart_services" <<'PY'
import json, re, sys

raw = sys.argv[1]
items = raw.split(',')
if not items:
    raise SystemExit('Service list for --allow-restart-services cannot be empty.')

pattern = re.compile(r'^[A-Za-z0-9@._:-]{1,128}$')
known_suffixes = (
    '.service',
    '.socket',
    '.timer',
    '.target',
    '.mount',
    '.automount',
    '.swap',
    '.path',
    '.slice',
    '.scope',
)
allowed_units = []
seen = set()
for item in items:
    if not item:
        raise SystemExit('Empty service name in --allow-restart-services.')
    if (
        item.startswith('-')
        or '..' in item
        or '/' in item
        or not pattern.fullmatch(item)
    ):
        raise SystemExit(f'Invalid systemd unit name for --allow-restart-services: {item}')
    unit = item if item.endswith(known_suffixes) else f'{item}.service'
    if unit not in seen:
        seen.add(unit)
        allowed_units.append(unit)

units_json = json.dumps(allowed_units, ensure_ascii=True)
print(
    "// Managed by install-remoteops-agent.sh (--allow-restart-services)\n"
    "polkit.addRule(function(action, subject) {\n"
    f"  var allowedUnits = {units_json};\n"
    '  var allowedVerbs = ["start", "stop", "restart"];\n'
    '  if (subject.user === "remoteops" && action.id === "org.freedesktop.systemd1.manage-units") {\n'
    '    var unit = action.lookup("unit");\n'
    '    var verb = action.lookup("verb");\n'
    '    if (unit && allowedUnits.indexOf(unit) !== -1 && verb && allowedVerbs.indexOf(verb) !== -1) {\n'
    '      return polkit.Result.YES;\n'
    '    }\n'
    '  }\n'
    '  return polkit.Result.NOT_HANDLED;\n'
    '});'
)
PY
)
fi

for file in remoteops-agent remoteops-agent-service remoteops-ssh-askpass remoteops-agent.service; do
  [[ -f "$package_dir/$file" ]] || { echo "Missing package file: $file" >&2; exit 1; }
done
if [[ -n "$config_source" ]]; then
  config_source=$(realpath "$config_source")
  python3 - "$config_source" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    c=json.load(f)
if not c.get('relay') or 'example.com' in c['relay']:
    raise SystemExit('Set a real Relay address in your configuration.')
PY
elif [[ ! -f /etc/remoteops/agent-config.json ]]; then
  echo 'First install requires a configured JSON file: install-remoteops-agent.sh /path/to/config.json' >&2
  exit 1
fi
if ! id remoteops >/dev/null 2>&1; then
  useradd --system --user-group --home-dir /var/lib/remoteops --shell /usr/sbin/nologin remoteops
fi
install -d -m 0755 /usr/lib/remoteops
install -d -m 0750 -o root -g remoteops /etc/remoteops
install -d -m 0700 -o remoteops -g remoteops /var/lib/remoteops /var/lib/remoteops/transfers
staged_config=""
staged_polkit_rule=""
cleanup() {
  rm -f /usr/lib/remoteops/remoteops-agent-service.new
  if [[ -n "$staged_config" ]]; then
    rm -f "$staged_config"
  fi
  if [[ -n "$staged_polkit_rule" ]]; then
    rm -f "$staged_polkit_rule"
  fi
}
trap cleanup EXIT

config_to_check=/etc/remoteops/agent-config.json
if [[ -n "$config_source" && "$config_source" != /etc/remoteops/agent-config.json ]]; then
  staged_config=$(mktemp /etc/remoteops/.agent-config.json.new.XXXXXX)
  install -m 0640 -o root -g remoteops "$config_source" "$staged_config"
  config_to_check="$staged_config"
fi
# Validate as the actual runtime account before overwriting config or disrupting an existing service.
install -m 0755 "$package_dir/remoteops-agent-service" /usr/lib/remoteops/remoteops-agent-service.new
runuser -u remoteops -- /usr/lib/remoteops/remoteops-agent-service.new --config "$config_to_check" --check-config
if [[ -n "$staged_config" ]]; then
  if [[ -f /etc/remoteops/agent-config.json ]]; then
    cp -p /etc/remoteops/agent-config.json "/etc/remoteops/agent-config.json.backup-$(date +%Y%m%d%H%M%S)"
  fi
  mv -f "$staged_config" /etc/remoteops/agent-config.json
  staged_config=""
fi
if [[ $allow_journal == 1 ]]; then
  if getent group systemd-journal >/dev/null 2>&1; then
    usermod -aG systemd-journal remoteops
  else
    echo 'Warning: systemd-journal group not found; skipping --allow-journal.' >&2
  fi
fi
if [[ -n "$polkit_rule_content" ]]; then
  install -d -m 0755 -o root -g root /etc/polkit-1/rules.d
  staged_polkit_rule=$(mktemp /etc/polkit-1/rules.d/.49-remoteops-agent-services.rules.new.XXXXXX)
  printf '%s\n' "$polkit_rule_content" > "$staged_polkit_rule"
  chmod 0644 "$staged_polkit_rule"
  chown root:root "$staged_polkit_rule"
  mv -f "$staged_polkit_rule" /etc/polkit-1/rules.d/49-remoteops-agent-services.rules
  staged_polkit_rule=""
fi
systemctl stop remoteops-agent.service 2>/dev/null || true
for file in remoteops-agent remoteops-agent-service remoteops-ssh-askpass; do
  install -m 0755 "$package_dir/$file" "/usr/lib/remoteops/$file.new"
  mv -f "/usr/lib/remoteops/$file.new" "/usr/lib/remoteops/$file"
done
install -m 0644 "$package_dir/remoteops-agent.service" /etc/systemd/system/remoteops-agent.service
systemctl daemon-reload
systemctl enable --now remoteops-agent.service
systemctl is-active --quiet remoteops-agent.service
echo 'RemoteOps Agent installed. Inspect status-remoteops-agent.sh for Relay connectivity.'
