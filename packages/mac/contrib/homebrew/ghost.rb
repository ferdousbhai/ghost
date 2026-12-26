# Homebrew Cask template for Ghost on Apple Silicon macOS.
#
# Release maintainer: set `version` to the GitHub release tag (without leading `v`)
# and `sha256` to the `ghost-macos-arm64.tar.gz` digest from that release's SHA256SUMS.
cask "ghost" do
  version "0.30.4"
  sha256 "REPLACE_WITH_SHA256_FROM_RELEASE_SHA256SUMS"

  url "https://github.com/ferdousbhai/ghost/releases/download/v#{version}/ghost-macos-arm64.tar.gz",
      verified: "github.com/ferdousbhai/ghost/"
  name "Ghost"
  desc "Personal ambient AI assistant with native Apple Silicon shell and loopback daemon"
  homepage "https://github.com/ferdousbhai/ghost"

  depends_on arch: :arm64
  depends_on macos: ">= :sequoia"

  app "Ghost.app"
  binary "#{appdir}/Ghost.app/Contents/Helpers/ghost"
  binary "#{appdir}/Ghost.app/Contents/Helpers/ghostd"
  binary "#{appdir}/Ghost.app/Contents/Helpers/icloud"

  caveats <<~EOS
    Ghost.app bundles ghostd, ghost, the unified icloud helper, LaunchAgents, and the macOS skill.

    1. Open Ghost.app and register background LaunchAgents in Settings (SMAppService).
    2. For read-only Apple Mail, Messages, and Notes queries, grant Full Disk Access ONLY to:
         #{appdir}/Ghost.app/Contents/Helpers/icloud
       Never grant Full Disk Access to ghostd or your terminal.
    3. Install the progressive-disclosure macOS skill:
         mkdir -p ~/.agents/skills/macos
         cp "#{appdir}/Ghost.app/Contents/Resources/skills/macos/SKILL.md" ~/.agents/skills/macos/SKILL.md
    4. Optional LiteRT-LM ANE config (used by com.ferdousbhai.litert-lm on 127.0.0.1:9379):
         mkdir -p ~/.litert-lm
         cp "#{appdir}/Ghost.app/Contents/Resources/litert-lm.config.json" ~/.litert-lm/config.json
  EOS

  zap trash: [
    "~/Library/Logs/Ghost",
    "~/Library/Preferences/com.ferdousbhai.ghost.plist",
  ]
end
