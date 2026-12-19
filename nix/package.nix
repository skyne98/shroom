# shroom: the terminal app (`shroom`/`shm`, also `shroom-tui`) and the
# desktop app (`shroom-gpui`, with a launcher entry). `nix build` / `nix run`
# from the flake, or `callPackage ./nix/package.nix { craneLib = crane.mkLib pkgs; }`.
#
# Two derivations: the dependencies (built from Cargo.toml + Cargo.lock alone,
# with every crate of the workspace stubbed out), then shroom on top of them.
# A change to shroom's own code reuses the first one as it is.
{
  lib,
  pkgs,
  craneLib,
  pkg-config,
  makeWrapper,
  makeDesktopItem,
  copyDesktopItems,
  fontconfig,
  freetype,
  libxkbcommon,
  libxcb,
  libx11,
  libxcursor,
  libxrandr,
  libxi,
  wayland,
  vulkan-loader,
  libglvnd,
  zstd,
  oniguruma,
  git,
  bash,
  # The mycelium source tree: the crates beside this checkout that the mesh
  # store builds on. Only as a path for cargo; never installed.
  mycelium,
}:

let
  # gpui links these and dlopens the GPU and windowing ones at run time.
  runtimeLibs = [
    fontconfig
    freetype
    libxkbcommon
    libxcb
    libx11
    libxcursor
    libxrandr
    libxi
    wayland
    vulkan-loader
    libglvnd
  ];

  # The fast tools a model can reach for: the ones that measured faster than
  # what a base system has, plus the workflow ones a coding agent uses. They
  # go on PATH for both front ends and `shroom <name>` runs them by name.
  bundled = with pkgs; [
    ripgrep
    fd
    ast-grep
    fselect
    tokei
    typos
    hexyl
    jaq
    yq-go
    fq
    qsv
    huniq
    b3sum
    sd
    ruplacer
    ouch
    xcp
    trashy
    dust
    procs
    hyperfine
    just
    watchexec
    delta
    difftastic
    jujutsu
    cargo-nextest
    sccache
    nh
    nvd
    comma
    nixfmt
  ];

  # Only what cargo reads: never the (huge) target/ of a local checkout, and
  # not the sample extension either (its edits are not the app's).
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      (lib.fileset.difference ../crates ../crates/ext/samples)
      # The window embeds the mark (sidebar, empty session).
      ./icons
    ];
  };

  # What both derivations share: the same flags and inputs, or cargo would
  # not reuse the dependencies it was handed.
  common = {
    inherit src;
    # cargo resolves the mesh crates as ../mycelium/crates from the
    # workspace root, the way a local checkout sits beside this one.
    postUnpack = ''
      mkdir -p ./mycelium
      ln -sfn ${mycelium} ./mycelium/crates
    '';
    pname = "shroom";
    version = "0.1.0";
    strictDeps = true;

    # The git dependencies, fetched once each as fixed outputs (no fetching
    # while the flake is evaluated).
    outputHashes = {
      "git+https://github.com/zed-industries/font-kit?rev=94b0f28166665e8fd2f53ff6d268a14955c82269#94b0f28166665e8fd2f53ff6d268a14955c82269" =
        "sha256-KXygi0olNQi5yM8eaJVykNDtbPMDjT+cWPBF8UrtXR4=";
      "git+https://github.com/zed-industries/scap?rev=4afea48c3b002197176fb19cd0f9b180dd36eaac#4afea48c3b002197176fb19cd0f9b180dd36eaac" =
        "sha256-BihiQHlal/eRsktyf0GI3aSWsUCW7WcICMsC2Xvb7kw=";
      "git+https://github.com/zed-industries/xim-rs.git?rev=16f35a2c881b815a2b6cdfd6687988e84f8447d8#16f35a2c881b815a2b6cdfd6687988e84f8447d8" =
        "sha256-pRT4Sz1JU9ros47/7pmIW9kosWOGMOItcnNd+VrvnpE=";
      "git+https://github.com/zeronsh/zui?rev=b564a34413bb7ef1da04121c4a287758f94993d9#b564a34413bb7ef1da04121c4a287758f94993d9" =
        "sha256-k7PI2NGIagNke4jKt3LNd5y40XMnwSHZYA+wiAozrOk=";
    };

    cargoExtraArgs = "--locked -p shroom-tui -p shroom-gpui -p shm-mcp";
    # The test suite runs in the dev shell (scripts/dev.sh cargo test); the
    # install check below proves both binaries start.
    doCheck = false;

    nativeBuildInputs = [ pkg-config ];
    # zstd (extism -> wasmtime) and onig (syntax highlighting) link the
    # system's copies when nixpkgs asks for them.
    buildInputs = runtimeLibs ++ [
      zstd
      oniguruma
    ];
  };

  cargoArtifacts = craneLib.buildDepsOnly (
    common
    // {
      # Straight to the build: a cargo check first would compile the whole
      # tree a second time, for metadata nobody reads.
      cargoCheckCommand = "true";
    }
  );
in
craneLib.buildPackage (
  common
  // {
    inherit cargoArtifacts;

    nativeBuildInputs = common.nativeBuildInputs ++ [
      makeWrapper
      copyDesktopItems
    ];

    desktopItems = [
      (makeDesktopItem {
        name = "shroom";
        desktopName = "Shroom";
        genericName = "Coding agent";
        comment = "Chat with a coding agent that works in your project";
        exec = "shroom-gpui";
        icon = "shroom";
        categories = [
          "Development"
          "Utility"
        ];
        startupWMClass = "shroom";
      })
    ];

    postInstall = ''
      ln -s shroom-tui $out/bin/shroom
      ln -s shroom-tui $out/bin/shm
      for size in 32 48 64 128 256; do
        install -Dm644 ${./icons}/shroom-$size.png \
          "$out/share/icons/hicolor/$size"x"$size/apps/shroom.png"
      done
    '';

    # Rewind and worktrees run git, the sh tool runs bash: present even when
    # launched from a bare desktop session. The GPU driver comes from
    # /run/opengl-driver on NixOS.
    postFixup = ''
      wrapProgram $out/bin/shroom-tui \
        --prefix PATH : ${lib.makeBinPath bundled} \
        --suffix PATH : ${lib.makeBinPath [ git bash ]}
      wrapProgram $out/bin/shroom-gpui \
        --prefix PATH : ${lib.makeBinPath bundled} \
        --suffix PATH : ${lib.makeBinPath [ git bash ]} \
        --prefix LD_LIBRARY_PATH : "/run/opengl-driver/lib:${lib.makeLibraryPath runtimeLibs}"
    '';

    doInstallCheck = true;
    installCheckPhase = ''
      $out/bin/shroom --version | grep -Fx "shroom 0.1.0"
      $out/bin/shm --version | grep -Fx "shroom 0.1.0"
      $out/bin/shroom-gpui --version | grep -Fx "shroom 0.1.0"
      $out/bin/shm-mcp --version | grep -Fx "shm-mcp 0.1.0"
      $out/bin/shroom tools | grep -q "^  rg "
      $out/bin/shroom rg --version | grep -q "^ripgrep "
      $out/bin/shroom nextest --version | grep -q "^cargo-nextest "
    '';

    passthru = { inherit cargoArtifacts; };

    meta = {
      description = "Coding agent harness with a terminal and a desktop app";
      homepage = "https://github.com/skyne98/shroom";
      mainProgram = "shroom";
      platforms = lib.platforms.linux;
    };
  }
)
