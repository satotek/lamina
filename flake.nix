{
  description = "Lamina — GPUI performance validation (phase 0)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  # nixpkgs moves its default rustc weeks after a Rust release, while CI takes
  # rustup's stable and GPUI adopts new std APIs as soon as they stabilise.
  # rust-overlay builds the toolchain from rust-toolchain.toml, so the dev
  # shell compiles with the same release as CI; `nix flake update
  # rust-overlay` is how it moves to a newer stable.
  inputs.rust-overlay = {
    url = "github:oxalica/rust-overlay";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );
    in
    {
      devShells = forAllSystems (
        pkgs:
        let
          # cargo, rustc, clippy and rustfmt as one toolchain.
          rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

          # Parallel agents build in separate worktrees. One shared target
          # directory keeps a single copy of the dependency builds (GPUI is
          # ~600 crates, several GB) instead of one per worktree. Cargo gives a
          # workspace crate the same artifact name in every worktree, though, so
          # a build in one worktree can leave another with a stale
          # lamina-core; touch its sources and rebuild when errors contradict
          # the code.
          sharedTarget = ''
            export CARGO_TARGET_DIR="''${XDG_CACHE_HOME:-$HOME/.cache}/lamina/target"
          '';

          # GPUI's Linux backend (wayland / x11 / wgpu) loads most of these at
          # runtime through dlopen, so they have to be on LD_LIBRARY_PATH as
          # well as available to pkg-config at build time.
          runtimeLibs =
            with pkgs;
            [
              alsa-lib
              fontconfig
              freetype
              libGL
              libX11
              libXcursor
              libXi
              libXrandr
              libXrender
              libxcb
              libxkbcommon
              openssl
              stdenv.cc.cc.lib
              vulkan-loader
              wayland
            ]
            # Mesa's lavapipe gives the headless smoke test a software Vulkan
            # device; without an ICD file wgpu finds no adapter at all.
            ++ lib.optionals pkgs.stdenv.hostPlatform.isx86_64 [ pkgs.mesa ];

          # GPUI's macOS backend links the system frameworks and compiles its
          # Metal shaders with `xcrun metal`, which only Xcode provides. Nix's
          # compiler wrapper and SDK would shadow both, so this shell adds the
          # Rust toolchain alone and leaves cc, the SDK and xcrun to Xcode.
          darwinShell = pkgs.mkShellNoCC {
            packages = with pkgs; [
              rustToolchain
              # libghostty-vt 1.0.1 requires Zig 0.17 to build from source.
              zig_0_17
            ];
            RUST_BACKTRACE = "1";
            # Since Xcode 26 the Metal compiler is a separate download, and
            # without it the GPUI build fails minutes in. Warn up front instead.
            shellHook = sharedTarget + ''
              if ! /usr/bin/xcrun metal --version >/dev/null 2>&1; then
                echo "lamina: the Metal Toolchain is missing; GPUI cannot compile its shaders." >&2
                echo "lamina: install it once with: xcodebuild -downloadComponent MetalToolchain" >&2
              fi
            '';
          };

          linuxShell = pkgs.mkShell {
            packages = with pkgs; [
              rustToolchain
              # fc-list/fc-match for checking what the headless GUI can render.
              fontconfig
              # CJK coverage for the Xvfb checks: without it Japanese text in a
              # scratch repository draws as tofu, which hides every path,
              # commit and diff bug this shell is meant to surface.
              noto-fonts-cjk-sans
              # LD_LIBRARY_PATH below points at Nix's glibc-linked libraries,
              # so the host's ssh-keygen fails to load. Signing tests and
              # `git log %G?` on SSH-signed commits need a Nix one.
              openssh
              pkg-config
              xvfb
              # libghostty-vt 1.0.1 requires Zig 0.17 to build from source.
              zig_0_17
            ];

            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;

            # Bare `-lxcb`/`-lxkbcommon` flags come from pkg-config; `cc` needs
            # the same paths for linking.
            LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;

            # `mkShell` does not run the pkg-config setup hook for `packages`,
            # and GPUI's font stack probes fontconfig through pkg-config.
            PKG_CONFIG_PATH = pkgs.lib.makeSearchPathOutput "dev" "lib/pkgconfig" (
              with pkgs;
              [
                alsa-lib
                fontconfig
                freetype
                libX11
                libXcursor
                libXi
                libXrandr
                libxcb
                libxkbcommon
                openssl
                vulkan-loader
                wayland
              ]
            );

            # libxkbcommon ships no compiled keymap tables; point it at the
            # X11 data instead of the (absent) /usr/share/X11/xkb.
            XKB_CONFIG_ROOT = "${pkgs.xkeyboard_config}/etc/X11/xkb";

            # GPUI resolves font families through fontconfig. Nix has no
            # /usr/share/fonts, so without this every text run falls back to a
            # missing ".SystemUIFont" and the window renders blank.
            FONTCONFIG_FILE = pkgs.makeFontsConf {
              fontDirectories = [
                pkgs.dejavu_fonts
                pkgs.liberation_ttf
                # The app's CJK fallback chain names Noto Sans CJK JP first.
                pkgs.noto-fonts-cjk-sans
              ];
            };

            VK_ICD_FILENAMES = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isx86_64 (
              "${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.x86_64.json"
            );

            RUST_BACKTRACE = "1";

            shellHook = sharedTarget;
          };
        in
        {
          default = if pkgs.stdenv.hostPlatform.isDarwin then darwinShell else linuxShell;
        }
      );
    };
}
