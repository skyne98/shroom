{
  description = "shroom: coding agent harness (terminal + desktop app)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # Builds the dependencies as a derivation of their own, keyed on
    # Cargo.lock and the manifests: a change to shroom's code rebuilds shroom,
    # not the ~680 crates under it.
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      each = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      shroom =
        pkgs:
        pkgs.callPackage ./nix/package.nix {
          craneLib = crane.mkLib pkgs;
        };
    in
    {
      packages = each (pkgs: rec {
        default = shroom pkgs;
        # The compiled dependencies alone: what a binary cache should hold so
        # that nobody builds them twice.
        deps = default.cargoArtifacts;
      });
      overlays.default = final: _prev: {
        shroom = shroom final;
      };
      apps = each (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.default}/bin/shroom";
        };
        desktop = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.default}/bin/shroom-gpui";
        };
      });
    };
}
