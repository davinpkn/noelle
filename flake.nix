{
  description = "noelle, a fast, ARM-ready, in-memory SQL Server-compatible database for tests, written in Rust";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    devshell = {
      url = "github:numtide/devshell";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    { self
    , nixpkgs
    , rust-overlay
    , devshell
    , flake-utils
    ,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [
            rust-overlay.overlays.default
            devshell.overlays.default
            # `cargo-llvm-cov`'s own test suite fails inside the Nix sandbox
            # (its fixtures run cargo against a scratch workspace), which kept
            # the whole devshell from building. The tool is only used here to
            # measure coverage, so its checks are skipped.
            (final: prev: {
              cargo-llvm-cov = prev.cargo-llvm-cov.overrideAttrs (_: {
                doCheck = false;
                doInstallCheck = false;
              });
            })
          ];
        };

        # Stable toolchain drives build/clippy/rustfmt; its component list and
        # channel live in rust-toolchain.toml. Nightly exists only so
        # `cargo fuzz` can compile with -Zsanitizer=address.
        rustStable = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        rustNightly = pkgs.rust-bin.nightly.latest.default;

        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustStable;
          rustc = rustStable;
        };

        cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);

        noelle = rustPlatform.buildRustPackage {
          pname = "noelle";
          version = cargoToml.workspace.package.version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "-p" "noelle" ];
          # The server's process-wide activity tests need one process per test
          # (handled by cargo-nextest in CI); skip cargo test inside Nix build.
          doCheck = false;

          meta = with pkgs.lib; {
            description = "A fast, ARM-ready, in-memory SQL Server-compatible database for tests";
            homepage = "https://github.com/davinpkn/noelle";
            license = with licenses; [ mit asl20 ];
            mainProgram = "noelle";
          };
        };
      in
      {
        devShells.default = pkgs.devshell.mkShell {
          imports = [ (pkgs.devshell.importTOML ./devshell.toml) ];

          packages = [
            rustStable
            pkgs.rust-analyzer
          ];

          env = [
            {
              name = "NOELLE_NIGHTLY_BIN";
              value = "${rustNightly}/bin";
            }
          ];

          commands = [
            {
              name = "fuzz";
              category = "test";
              help = "Run a fuzz target with the nightly toolchain (usage: fuzz <target> [args...])";
              command = ''
                PATH="$NOELLE_NIGHTLY_BIN:$PATH" cargo fuzz run "$@"
              '';
            }
            {
              name = "nightly";
              category = "test";
              help = "Open a shell where cargo/rustc resolve to the nightly toolchain";
              command = ''
                PATH="$NOELLE_NIGHTLY_BIN:$PATH" bash --init-file <(echo 'export PATH')
              '';
            }
          ];
        };

        packages = {
          inherit noelle;
          default = noelle;
        };

        apps.default = flake-utils.lib.mkApp {
          drv = noelle;
        };

        formatter = pkgs.nixpkgs-fmt;
      }
    );
}
