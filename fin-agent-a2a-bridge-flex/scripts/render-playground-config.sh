#!/bin/sh
# Renders the gitignored playground API config from the tracked template.
# Secrets come from the workspace .env.local (KEY: value lines); nothing is printed.
# usage: sh scripts/render-playground-config.sh [path/to/.env.local]
set -eu

env_file="${1:-../.env.local}"
template="playground/templates/api.yaml"
out="playground/config/api.yaml"

[ -f "$env_file" ] || { echo "render: $env_file not found" >&2; exit 1; }

# Reads the value of KEY from a "KEY: value" line. Prints nothing if the key is absent.
get() {
  awk -v k="$1" 'index($0, k ": ") == 1 { sub(/\r$/, ""); print substr($0, length(k) + 3); exit }' "$env_file"
}

token=$(get FIN_AGENT_ACCESS_TOKEN)
secret=$(get FIN_WEBHOOK_SECRET)
region=$(get FIN_REGION)
region=${region:-us}

[ -n "$token" ] || { echo "render: FIN_AGENT_ACCESS_TOKEN missing in $env_file" >&2; exit 1; }
[ -n "$secret" ] || { echo "render: FIN_WEBHOOK_SECRET missing in $env_file" >&2; exit 1; }

# awk gsub() treats & and \ specially in the replacement; reject them rather than escape.
case "$token$secret$region" in
  *'&'*|*'\'*) echo "render: values must not contain & or backslash" >&2; exit 1 ;;
esac
case "$region" in us|eu|au) ;; *) echo "render: FIN_REGION must be us, eu or au" >&2; exit 1 ;; esac

umask 077
awk -v t="$token" -v s="$secret" -v r="$region" '
  { gsub(/REPLACE_WITH_INTERCOM_ACCESS_TOKEN/, t); gsub(/REPLACE_WITH_WEBHOOK_SECRET/, s); gsub(/REPLACE_WITH_FIN_REGION/, r); print }
' "$template" > "$out"
echo "render: wrote $out"
