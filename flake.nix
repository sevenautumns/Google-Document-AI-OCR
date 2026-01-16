{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    utils.url = "github:numtide/flake-utils";
    devshell.url = "github:numtide/devshell";
  };

  outputs =
    {
      nixpkgs,
      devshell,
      utils,
      ...
    }:
    utils.lib.eachSystem [ "aarch64-linux" "x86_64-linux" ] (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ devshell.overlays.default ];
        };
      in
      {
        packages = {
          google-document-ai-ocr = pkgs.rustPlatform.buildRustPackage {
            name = "google-document-ai-ocr";
            src = ./.;
            cargoLock = {
              lockFile = ./Cargo.lock;
            };
          };
        };
        devShells.default = pkgs.mkShell {
          nativeBuildInputs = with pkgs; [
            cargo-audit
            cargo-outdated
            cargo-tarpaulin
            cargo-watch
            rust-analyzer
            treefmt
            nixfmt-rfc-style
            pdftk
          ];
        };
      }
    );
}
