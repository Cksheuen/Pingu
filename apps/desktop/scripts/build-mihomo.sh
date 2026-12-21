#!/bin/bash
set -euo pipefail

# Keep the route fix reproducible instead of silently replacing the sidecar
# with whichever Mihomo happens to be installed on the build host.
desktop_dir="$(cd "$(dirname "$0")/.." && pwd)"
source_dir="$(mktemp -d "${TMPDIR:-/tmp}/pingu-mihomo.XXXXXX")"
trap 'rm -rf "$source_dir"' EXIT
revision=ab405bad5beeeac8b003bb01f60f134f6df54471
git clone --quiet --depth 1 --branch v1.19.31 https://github.com/MetaCubeX/mihomo.git "$source_dir"
test "$(git -C "$source_dir" rev-parse HEAD)" = "$revision"
git -C "$source_dir" apply "$desktop_dir/mihomo-patches/macos-system-route.patch"
git -C "$source_dir" apply "$desktop_dir/mihomo-patches/fakeip-continuity.patch"
cd "$source_dir"
go test -tags with_gvisor ./listener/sing_tun ./component/fakeip -run TestPingu
case "$(go env GOOS)/$(go env GOARCH)" in
  darwin/arm64) target=aarch64-apple-darwin ;;
  darwin/amd64) target=x86_64-apple-darwin ;;
  *) echo 'This sidecar build is for macOS.' >&2; exit 1 ;;
esac
mkdir -p "$desktop_dir/src-tauri/binaries"
CGO_ENABLED=0 go build -tags with_gvisor -trimpath \
  -ldflags '-s -w -X github.com/metacubex/mihomo/constant.Version=v1.19.31-pingu-route2' \
  -o "$desktop_dir/src-tauri/binaries/mihomo-$target" .
"$desktop_dir/src-tauri/binaries/mihomo-$target" -v
