# frozen_string_literal: true

# Tap: Blackshield-Company/homebrew-tap
#   brew tap Blackshield-Company/tap
#   brew install openshield

class Openshield < Formula
  desc "The harness that learns. The agent that decides"
  homepage "https://github.com/Blackshield-Company/openshield"
  version "1.2.2"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/Blackshield-Company/openshield/releases/download/v1.2.2/openshield-aarch64-apple-darwin.tar.gz"
      sha256 "0afcca002bf838abcd512e16bd604a1389bb54a55bd029d98861c140d591e3cf"
    end

    on_intel do
      url "https://github.com/Blackshield-Company/openshield/releases/download/v1.2.2/openshield-x86_64-apple-darwin.tar.gz"
      sha256 "beecd3be2720a81224ef09fc4ac49d87e15a76676e253779fa4a8f8faec480e6"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Blackshield-Company/openshield/releases/download/v1.2.2/openshield-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "85385845a178354b0226960049a8be6804e4e01463c11870e53f9a71fc3e9a63"
    end

    on_intel do
      url "https://github.com/Blackshield-Company/openshield/releases/download/v1.2.2/openshield-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "790b3907939b93033ee3e23836e1410034b28784a8fb06a5e5376df2ef6ee858"
    end
  end

  def install
    bin.install "openshield"
    prefix.install "LICENSE", "README.md"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/openshield --version")
  end
end
