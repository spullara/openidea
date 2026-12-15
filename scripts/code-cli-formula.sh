#!/bin/sh
# Prints the Homebrew formula of an openidea-code release, from its .sha256 assets.
#   scripts/code-cli-formula.sh code-cli-v0.1.0 [owner/repo] > Formula/openidea-code.rb
set -eu
tag=${1:?usage: code-cli-formula.sh <code-cli-vX.Y.Z> [owner/repo]}
repo=${2:-spullara/openidea}
version=${tag#code-cli-v}
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
gh release download "$tag" -R "$repo" -p 'openidea-code-*.tar.gz.sha256' -D "$dir"
sha() {
  file="$dir/openidea-code-$1.tar.gz.sha256"
  [ -s "$file" ] || { echo "missing $(basename "$file") in $tag" >&2; exit 1; }
  cut -d' ' -f1 "$file"
}
url="https://github.com/$repo/releases/download/$tag/openidea-code"
cat <<EOF
class OpenideaCode < Formula
  desc "OpenIDEA search, code insight and refactoring tools from a shell"
  homepage "https://github.com/$repo"
  version "$version"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "$url-macos-aarch64.tar.gz"
      sha256 "$(sha macos-aarch64)"
    end
    on_intel do
      url "$url-macos-x86_64.tar.gz"
      sha256 "$(sha macos-x86_64)"
    end
  end

  on_linux do
    on_arm do
      url "$url-linux-aarch64.tar.gz"
      sha256 "$(sha linux-aarch64)"
    end
    on_intel do
      url "$url-linux-x86_64.tar.gz"
      sha256 "$(sha linux-x86_64)"
    end
  end

  def install
    bin.install "openidea-code"
  end

  test do
    assert_match "openidea-code", shell_output("#{bin}/openidea-code --version")
  end
end
EOF
