{
  description = "shroom: coding agent harness (terminal + desktop app)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # Builds the dependencies as a derivation of their own, keyed on
    # Cargo.lock and the manifests: a change to shroom's code rebuilds shroom,
    # not the ~680 crates under it.
    crane.url = "github:ipetkov/crane";
    # The mesh: a session's log on a Stream another app can read. A path
    # input for the checkout beside this one; the build only needs the
    # source tree, and the consumer (the nixos flake) points it at the
    # checkout it wants.
    mycelium = {
      # The crates directory, not the whole checkout: a path input is copied
      # whole, and mycelium's target directory is 8 GB. cargo resolves the
      # mesh crates as ../mycelium/crates/mycelium.
      url = "path:/home/fox/Project/mycelium/crates";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      mycelium,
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
          inherit mycelium;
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
