# Homebrew formula template for tap `mattsoldo/homebrew-tap` (Formula/marksheet.rb).
# Update `version` and `sha256` entries from the GitHub Release SHA256SUMS file.
class Marksheet < Formula
  desc "Plain-text, Git-friendly spreadsheets with deterministic formulas and XLSX round-trip"
  homepage "https://marksheet.dev"
  version "0.1.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/mattsoldo/marksheet/releases/download/v#{version}/marksheet-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_SHA256_FROM_RELEASE"
    else
      url "https://github.com/mattsoldo/marksheet/releases/download/v#{version}/marksheet-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_SHA256_FROM_RELEASE"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/mattsoldo/marksheet/releases/download/v#{version}/marksheet-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_SHA256_FROM_RELEASE"
    else
      url "https://github.com/mattsoldo/marksheet/releases/download/v#{version}/marksheet-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_SHA256_FROM_RELEASE"
    end
  end

  def install
    bin.install "marksheet"
  end

  test do
    system bin/"marksheet", "init", testpath/"demo.ms"
    assert_match "PASS", shell_output("#{bin}/marksheet test #{testpath}/demo.ms")
  end
end
