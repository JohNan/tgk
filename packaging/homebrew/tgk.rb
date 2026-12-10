# Template for the Homebrew cask in terminal-graphics/homebrew-tap.
# Filled in by `cargo xtask package` during releases (formatted for `brew style`).
cask "tgk" do
  version "@VERSION@"
  sha256 "@SHA256@"

  url "https://github.com/terminal-graphics/tgk/releases/download/v#{version}/tgk-#{version}-macos-arm64.zip",
      verified: "github.com/terminal-graphics/tgk/"
  name "tgk"
  desc "Images, interactive charts, and web pages in your terminal"
  homepage "https://www.tgk.dev/"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on arch: :arm64
  depends_on macos: :sequoia

  binary "tgk-#{version}-macos-arm64/bin/tg"
  bash_completion "tgk-#{version}-macos-arm64/share/bash-completion/completions/tg"
  zsh_completion "tgk-#{version}-macos-arm64/share/zsh/site-functions/_tg"
  fish_completion "tgk-#{version}-macos-arm64/share/fish/vendor_completions.d/tg.fish"

  zap trash: [
    "/private/var/folders/*/*/C/dev.tgk.ladybird-runtime",
    "~/Library/Caches/tgk",
  ]
end
