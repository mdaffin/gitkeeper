{
  description = "Work on one branch. Split off pull requests from individual commits.";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      nixpkgs,
      rust-overlay,
      crane,
      ...
    }:
    let
      forEachSystem = nixpkgs.lib.genAttrs nixpkgs.lib.systems.flakeExposed;

      # Use the project's own toolchain file when it has one.
      toolchainFile = builtins.head (
        builtins.filter builtins.pathExists [
          ./rust-toolchain.toml
          ./rust-toolchain
        ]
        ++ [ null ]
      );

      pkgsFor =
        system:
        import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };

      # The project's primary (default) toolchain. `extensions` are added
      # only when no toolchain file pins the components itself.
      mkToolchain =
        pkgs: extensions:
        if toolchainFile != null then
          pkgs.rust-bin.fromRustupToolchainFile toolchainFile
        else
          pkgs.rust-bin.stable.latest.default.override { inherit extensions; };

      mkGitkeeper =
        pkgs:
        let
          craneLib = (crane.mkLib pkgs).overrideToolchain (p: mkToolchain p [ ]);
        in
        craneLib.buildPackage {
          src = craneLib.cleanCargoSource ./.;
          strictDeps = true;

          nativeBuildInputs = with pkgs; [
            pkg-config
            git # the test suite shells out to git
          ];
          buildInputs = with pkgs; [ openssl ];
        };
    in
    {
      packages = forEachSystem (
        system:
        let
          gitkeeper = mkGitkeeper (pkgsFor system);
        in
        {
          default = gitkeeper;
        }
      );

      apps = forEachSystem (
        system:
        let
          gitkeeper = mkGitkeeper (pkgsFor system);
        in
        {
          default = {
            type = "app";
            program = "${gitkeeper}/bin/gitkeeper";
          };
        }
      );

      devShells = forEachSystem (
        system:
        let
          pkgs = pkgsFor system;

          toolchain = mkToolchain pkgs [
            "rust-src"
            "rustfmt"
          ];

          nightly = pkgs.rust-bin.nightly.latest.default.override {
            extensions = [
              "rust-src"
              "rustfmt"
            ];
          };

          cargoNightly = pkgs.writeShellScriptBin "cargo-nightly" ''
            exec env PATH=${nightly}/bin:"$PATH" ${nightly}/bin/cargo "$@"
          '';
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              toolchain
              cargoNightly
              openssl
              pkg-config
              git
              gh
              cargo-deny
              cargo-edit
              cargo-watch
              cargo-nextest
              ripgrep
              rust-analyzer
            ];

            env = {
              # Required by rust-analyzer
              RUST_SRC_PATH = "${toolchain}/lib/rustlib/src/rust/library";
            };
          };
        }
      );
    };
}
