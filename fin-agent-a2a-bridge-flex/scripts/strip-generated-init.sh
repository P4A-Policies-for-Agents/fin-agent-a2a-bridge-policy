#!/bin/sh
# Copyright 2026 Salesforce, Inc. All rights reserved.
#
# Removes the Flex `init` entrypoint that `cargo anypoint config-gen` appends to
# src/generated/config.rs. The policy defines its own `init` in src/lib.rs because it must
# register the region-derived Intercom host with `abi.service_create`, and two `init`
# functions would export the same Flex ABI symbols.
#
# Fail-closed: the script only strips the exact service-less init it expects. If config-gen
# ever emits a different init (for example one that registers `format: service` properties),
# the build stops so those registrations can be merged into src/lib.rs by hand.
set -eu

file="$1"
marker='^#\[pdk::hl::entrypoint_flex'

count=$(grep -c "$marker" "$file" || true)
if [ "$count" = "0" ]; then
    exit 0 # already stripped
fi
if [ "$count" != "1" ]; then
    echo "strip-generated-init: expected one generated init in $file, found $count" >&2
    exit 1
fi

# cargo-anypoint versions differ in the attribute they emit for the service-less init:
# 1.8.x writes `entrypoint_flex`, 1.11+ writes `entrypoint_flex_light`. Both carry the same
# body, so accept either attribute, but require that body exactly.
expected_body='fn init(abi: &dyn pdk::flex_abi::api::FlexAbi) -> Result<(), anyhow::Error> {
    abi.setup()?;
    Ok(())
}'
actual=$(sed -n "/$marker/,\$p" "$file")
attr=$(printf '%s\n' "$actual" | sed -n '1p')
body=$(printf '%s\n' "$actual" | sed '1d')
case "$attr" in
    '#[pdk::hl::entrypoint_flex]' | '#[pdk::hl::entrypoint_flex_light]') ;;
    *) attr_ok=no ;;
esac
if [ "${attr_ok:-yes}" = "no" ] || [ "$body" != "$expected_body" ]; then
    echo "strip-generated-init: unexpected generated init in $file; merge it into src/lib.rs init" >&2
    exit 1
fi

tmp="$file.tmp"
sed "/$marker/,\$d" "$file" > "$tmp"
mv "$tmp" "$file"
