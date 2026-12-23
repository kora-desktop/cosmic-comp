# shellcheck shell=bash
# Sourced by a check. Its clients land in the realm of the workspace slice it runs in, shown only
# while a registry calls it active: this starts one. Outside a workspace it does nothing.
ws=$(grep -o 'workspace-[A-Za-z0-9_-]*\.slice' /proc/self/cgroup | tail -n1 | sed 's/^workspace-//; s/\.slice$//' || true)
if [ -n "$ws" ]; then
	reg=${GRANTS_CHECK:-}
	if [ -z "$reg" ]; then
		grants=$(cd "$(dirname "${BASH_SOURCE[0]}")/../grants-check" && pwd)
		cargo build --quiet --manifest-path "$grants/Cargo.toml"
		reg=$grants/target/debug/grants-check
	fi
	export CC_BUS_SERVICE="exec '$reg' registry allow '$ws' none ''" COSMIC_WORKSPACES=1
fi
