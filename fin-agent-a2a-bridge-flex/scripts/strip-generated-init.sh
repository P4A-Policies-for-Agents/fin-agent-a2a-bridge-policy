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

expected='#[pdk::hl::entrypoint_flex_light]
fn init(abi: &dyn pdk::flex_abi::api::FlexAbi) -> Result<(), anyhow::Error> {
    abi.setup()?;
    Ok(())
}'
actual=$(sed -n "/$marker/,\$p" "$file")
if [ "$actual" != "$expected" ]; then
    echo "strip-generated-init: unexpected generated init in $file; merge it into src/lib.rs init" >&2
    exit 1
fi

tmp="$file.tmp"
sed "/$marker/,\$d" "$file" > "$tmp"
mv "$tmp" "$file"
