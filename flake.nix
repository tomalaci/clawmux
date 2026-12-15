{
  description = "clawmux: long-lived Claude Code sessions in tmux";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = {
    self,
    nixpkgs,
  }: let
    systems = ["x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin"];
    forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
  in {
    packages = forAll (pkgs: rec {
      clawmux = pkgs.rustPlatform.buildRustPackage {
        pname = "clawmux";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        src = self;
        cargoLock.lockFile = ./Cargo.lock;
        # The end-to-end tests run a private tmux server and a fake claude.
        nativeCheckInputs = [pkgs.tmux pkgs.python3 pkgs.git];
        postPatch = "patchShebangs tests/fixtures";
        meta = {
          description = "Long-lived Claude Code sessions in tmux";
          homepage = "https://github.com/tomalaci/clawmux";
          license = with pkgs.lib.licenses; [mit asl20];
          mainProgram = "clawmux";
        };
      };
      default = clawmux;
    });

    devShells = forAll (pkgs: {
      default = pkgs.mkShell {
        packages = with pkgs; [cargo rustc rustfmt clippy rust-analyzer tmux python3 git];
      };
    });
  };
}
