{
  description = "Beamshift";
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    agentic-vm.url = "github:xdevs23/agentic-vm";
    sherpa-onnx-src = {
      url = "github:xdevs23/sherpa-onnx/v1.13.8-nemo";
      flake = false;
    };
    lucide-src = {
      url = "github:lucide-icons/lucide/1.88.0";
      flake = false;
    };
  };
  outputs = { self, nixpkgs, agentic-vm, sherpa-onnx-src, lucide-src, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];

      workspaceCrates = [
        "actor"
        "agent-protocol"
        "agentd"
        "clipboard-shim"
        "confined-fs"
        "contracts"
        "core"
        "daemon"
        "daemon-protocol"
        "guest-wire"
        "harness"
        "harness-agy"
        "harness-cc"
        "harness-codex"
        "harness-pi"
        "harnesses"
        "host-memory"
        "http-range"
        "icon-tools"
        "isolated-vm"
        "ledger"
        "llm-provider"
        "pty"
        "registry"
        "registry-build"
        "server"
        "skills"
        "store"
        "voice"
        "web"
      ];

      harnessCrates = builtins.filter (nixpkgs.lib.hasPrefix "harness-") workspaceCrates;

      isLicenseFree = lib: lic:
        if builtins.isAttrs lic && lic ? licenseType && lib.licenses ? evaluateProperty then
          lib.licenses.evaluateProperty (item: (item.free or false) == true) true lic
        else
          builtins.isAttrs lic && (lic.free or false) == true;

      isPackageNonfree = lib: pkg:
        let
          hasLicense = pkg ? meta && pkg.meta ? license;
          licenses = lib.toList (pkg.meta.license or [ ]);
        in
        if !hasLicense || licenses == [ ] then
          true
        else
          builtins.any (lic: !(isLicenseFree lib lic)) licenses;

      packageBinary = lib: pkg:
        let
          mainProgram = pkg.meta.mainProgram or null;
        in
        if builtins.isString mainProgram && mainProgram != "" then
          lib.getExe pkg
        else
          null;

      manifestEntryFor = lib: includeBinary: pkg:
        let
          binary = if includeBinary then packageBinary lib pkg else null;
        in
        {
          nonfree = isPackageNonfree lib pkg;
        } // lib.optionalAttrs (binary != null) {
          inherit binary;
        };

      mergeManifestEntries = lib: prev: next:
        let
          binary = if next ? binary then next.binary else prev.binary or null;
        in
        {
          nonfree = prev.nonfree || next.nonfree;
        } // lib.optionalAttrs (binary != null) {
          inherit binary;
        };

      manifestPackagesFrom = lib: includeBinary: pkgList:
        builtins.foldl'
          (acc: pkg:
            let
              name = builtins.unsafeDiscardStringContext (lib.getName pkg);
              entry = manifestEntryFor lib includeBinary pkg;
              merged = if acc ? ${name} then mergeManifestEntries lib acc.${name} entry else entry;
            in
            acc // { ${name} = merged; })
          { }
          (builtins.filter lib.isDerivation pkgList);

      minAgyVersion = "1.6.2";

      wrapAgyPackageFor = pkgs: agyPkg:
        let
          version = pkgs.lib.getVersion agyPkg;
        in
        if !(pkgs.lib.versionAtLeast version minAgyVersion) then
          throw "beamshift requires antigravity-cli >= ${minAgyVersion}, got ${version}"
        else
          pkgs.symlinkJoin {
            pname = pkgs.lib.getName agyPkg;
            inherit version;
            paths = [ agyPkg ];
            nativeBuildInputs = [ pkgs.makeWrapper ];
            postBuild = ''
              rm "$out/bin/agy"
              makeWrapper "${agyPkg}/bin/agy" "$out/bin/agy" \
                --set-default AGY_CLI_FORCE_FILE_TOKEN_STORAGE 1
            '';
            meta = agyPkg.meta;
            passthru = (agyPkg.passthru or { }) // {
              unwrapped = agyPkg;
            };
          };

      beamshiftHarnessPkgsFor = system:
        let
          raw = import agentic-vm.inputs.nixpkgs {
            inherit system;
            config.allowUnfree = true;
          };
          sourcesPath = "${agentic-vm}/harnesses/agy/sources.json";
          baseAgy =
            if builtins.pathExists sourcesPath then
              let
                sources = raw.lib.importJSON sourcesPath;
              in
              if raw.lib.versionOlder raw.antigravity-cli.version sources.version then
                raw.antigravity-cli.overrideAttrs (_: prevAttrs: {
                  passthru = prevAttrs.passthru // {
                    inherit sources;
                  };
                })
              else
                raw.antigravity-cli
            else
              raw.antigravity-cli;
        in
        raw // {
          antigravity-cli = wrapAgyPackageFor raw baseAgy;
        };

      evaluatedHarnessGuestFor = system:
        let
          agenticNixpkgs = agentic-vm.inputs.nixpkgs;
          ultraVm = agentic-vm.inputs.ultra-vm;
          guestNixpkgs = ultraVm.inputs.nixpkgs-guest;
          lib = guestNixpkgs.lib;
          vmLib = agentic-vm.lib.perSystem.${system};
          harnessPkgs = beamshiftHarnessPkgsFor system;
          harnessModules = agenticNixpkgs.lib.concatMap
            (name: (import "${agentic-vm}/harnesses/${name}" { pkgs = harnessPkgs; }).guestModules)
            (builtins.attrNames vmLib.harnesses);
          evaluated = guestNixpkgs.lib.nixosSystem {
            inherit system;
            specialArgs = ultraVm.nixosModules.foundrixSpecialArgs // {
              inherit harnessPkgs;
              ftlproxy = ultraVm.inputs.ftlproxy;
            };
            modules = [
              ultraVm.inputs.microvm.nixosModules.microvm
              ultraVm.nixosModules.guest
              "${ultraVm}/guest/gpu.nix"
              "${agentic-vm}/common/guest.nix"
              {
                isolatedVm = {
                  voidport = ultraVm.packages.${system}.voidport;
                  voidportTag = "voidport-0";
                  qemu = ultraVm.packages.${system}.qemu;
                };
              }
            ] ++ harnessModules;
          };
        in
        {
          inherit lib;
          systemPackages = evaluated.config.environment.systemPackages;
        };

      harnessPackageFrom = guest: pname:
        let
          matches = builtins.filter
            (pkg: guest.lib.isDerivation pkg && guest.lib.getName pkg == pname)
            guest.systemPackages;
        in
        if matches != [ ] then
          builtins.head matches
        else
          throw "harness package ${pname} not found in agentic-vm guest systemPackages";

      hostHarnessManifestFor = system: pkgs:
        let
          guest = evaluatedHarnessGuestFor system;
        in
        (pkgs.formats.json { }).generate "beamshift-harness-manifest.json" {
          packages = manifestPackagesFrom guest.lib false guest.systemPackages;
        };

      cleanWorkspaceArtifacts = ''
        for pkg in \
          beamshift \
          beamshift_actor beamshift-actor \
          beamshift_agent_protocol beamshift-agent-protocol \
          beamshift_agentd beamshift-agentd \
          beamshift_guest beamshift-guest \
          beamshift_confined_fs beamshift-confined-fs \
          beamshift_core beamshift-core \
          beamshift_contracts beamshift-contracts \
          beamshift_http_range beamshift-http-range \
          beamshift_ledger beamshift-ledger \
          beamshift_llm_provider beamshift-llm-provider \
          beamshift_store beamshift-store \
          beamshift_host_memory beamshift-host-memory \
          beamshift_pty beamshift-pty \
          beamshift_registry beamshift-registry \
          beamshift_registry_build beamshift-registry-build \
          beamshift_daemon beamshift-daemon \
          beamshift_daemon_protocol beamshift-daemon-protocol \
          beamshift_guest_wire beamshift-guest-wire \
          beamshift_harness beamshift-harness \
          beamshift_harness_agy beamshift-harness-agy \
          beamshift_harness_cc beamshift-harness-cc \
          beamshift_harness_codex beamshift-harness-codex \
          beamshift_harness_pi beamshift-harness-pi \
          beamshift_harnesses beamshift-harnesses \
          beamshift_isolated_vm beamshift-isolated-vm \
          beamshift_voice beamshift-voice \
          beamshift_server beamshift-server \
          beamshift_skills beamshift-skills \
          beamshift_web beamshift-web \
          beamshift_clipboard_shim beamshift-clipboard-shim \
          beamshift_icon_tools beamshift-icon-tools \
          beamshift_ctl beamshift-ctl \
          beamshift_vm_filesd beamshift-vm-filesd \
          beamshift_mcp_stdio beamshift-mcp-stdio \
          beamshift_board_notify beamshift-board-notify \
          wl_copy wl-copy wl_paste wl-paste; do
          find /build/target -maxdepth 5 \
            \( -name "''${pkg}-*" -o -name "lib''${pkg}-*" -o -name "''${pkg}" -o -name "''${pkg}.*" \) \
            -exec rm -rf {} +
        done
      '';

      writeStubCrate = name: ''
        mkdir -p "$out/crates/${name}/src"
        cp ${./crates + "/${name}/Cargo.toml"} "$out/crates/${name}/Cargo.toml"
        ${if name == "server" then ''
          : > "$out/crates/${name}/src/lib.rs"
          printf 'fn main() {}\n' > "$out/crates/${name}/src/main.rs"
          printf 'fn main() {}\n' > "$out/crates/${name}/build.rs"
        '' else if name == "clipboard-shim" then ''
          : > "$out/crates/${name}/src/lib.rs"
        '' else if name == "agentd" then ''
          printf 'fn main() {}\n' > "$out/crates/${name}/src/main.rs"
        '' else if name == "icon-tools" then ''
          printf 'fn main() {}\n' > "$out/crates/${name}/src/main.rs"
        '' else if name == "daemon" then ''
          : > "$out/crates/${name}/src/lib.rs"
          printf 'fn main() {}\n' > "$out/crates/${name}/build.rs"
        '' else ''
          : > "$out/crates/${name}/src/lib.rs"
          ${nixpkgs.lib.optionalString (builtins.pathExists (./crates + "/${name}/build.rs")) ''
            printf 'fn main() {}\n' > "$out/crates/${name}/build.rs"
          ''}
        ''}
      '';

      cargoVendorFor = pkgs: pkgs.rustPlatform.importCargoLock {
        lockFile = ./Cargo.lock;
      };

      shortNixHash = value:
        builtins.substring 0 16 (builtins.hashString "sha256" (builtins.unsafeDiscardStringContext (toString value)));

      daemonSrcFor = pkgs:
        let
          fs = pkgs.lib.fileset;
          daemonCrates = [
            "actor"
            "contracts"
            "core"
            "daemon"
            "daemon-protocol"
            "guest-wire"
            "isolated-vm"
            "pty"
          ];
        in
        fs.toSource {
          root = ./.;
          fileset = fs.unions ([
            ./Cargo.toml
            ./Cargo.lock
          ] ++ map (c: ./crates + "/${c}") daemonCrates);
        };

      daemonBuildHashFor = pkgs:
        shortNixHash "${daemonSrcFor pkgs}:${pkgs.rustc.drvPath}:${(cargoVendorFor pkgs).drvPath}";

      guestBuildHashFor = pkgs:
        shortNixHash "${(guestSrcFor pkgs).drvPath}:${(beamshiftGuestDepsFor pkgs).drvPath}";

      cargoConfigFor = pkgs: (pkgs.formats.toml { }).generate "beamshift-cargo-config.toml" {
        source.crates-io.replace-with = "vendored-sources";
        source.vendored-sources.directory = "${cargoVendorFor pkgs}";
      };

      setupCargoEnv = pkgs: src: ''
        mkdir -p /build/cargo-home /build/src
        cp "${cargoConfigFor pkgs}" /build/cargo-home/config.toml
        cp -r "${src}/." /build/src/
        chmod -R u+w /build/src
        cd /build/src
      '';

      packTargetCache = ''
        mkdir -p "$out"
        tar --format=posix -C /build -cf - target | zstd -T0 -1 -q -o "$out/target.tar.zst"
      '';

      unpackTargetCache = deps: ''
        zstd -dc "${deps}/target.tar.zst" | tar -xf - -C /build
      '';

      depsSrcFor = pkgs: pkgs.runCommand "beamshift-deps-src" { } (''
        mkdir -p "$out/crates"
        cp ${./Cargo.toml} "$out/Cargo.toml"
        cp ${./Cargo.lock} "$out/Cargo.lock"
      '' + pkgs.lib.concatMapStrings writeStubCrate workspaceCrates);

      webWasmSrcFor = pkgs:
        let
          fs = pkgs.lib.fileset;
          realWebCrates = fs.toSource {
            root = ./.;
            fileset = fs.unions [
              ./crates/contracts
              ./crates/web/Cargo.toml
              ./crates/web/build.rs
              ./crates/web/lucide-icons.json
              ./crates/web/src
            ];
          };
          stubMembers = builtins.filter (c: c != "contracts" && c != "web") workspaceCrates;
        in
        pkgs.runCommand "beamshift-web-wasm-src" { } (''
          mkdir -p "$out/crates"
          cp ${./Cargo.toml} "$out/Cargo.toml"
          cp ${./Cargo.lock} "$out/Cargo.lock"
          cp -r ${realWebCrates}/crates/contracts "$out/crates/contracts"
          cp -r ${realWebCrates}/crates/web "$out/crates/web"
        '' + pkgs.lib.concatMapStrings writeStubCrate stubMembers);

      webCssSrcFor = pkgs:
        let
          fs = pkgs.lib.fileset;
        in
        fs.toSource {
          root = ./.;
          fileset = fs.unions [
            ./crates/web/index.html
            ./crates/web/style.css
            ./crates/web/lucide-icons.json
            ./crates/web/src
          ];
        };

      nativeSrcFor = pkgs:
        let
          fs = pkgs.lib.fileset;
          nativeCrates = builtins.filter (c: c != "web") workspaceCrates;
          realNativeCrates = fs.toSource {
            root = ./.;
            fileset = fs.unions ([
              ./Cargo.toml
              ./Cargo.lock
              ./LICENSE
              ./guest/agy-board-bash-env.sh
            ] ++ map (c: ./crates + "/${c}") nativeCrates);
          };
        in
        pkgs.runCommand "beamshift-native-src" { } (''
          mkdir -p "$out/crates" "$out/guest"
          cp ${realNativeCrates}/Cargo.toml "$out/Cargo.toml"
          cp ${realNativeCrates}/Cargo.lock "$out/Cargo.lock"
          cp ${realNativeCrates}/LICENSE "$out/LICENSE"
          cp ${realNativeCrates}/guest/agy-board-bash-env.sh "$out/guest/agy-board-bash-env.sh"
          for c in ${pkgs.lib.escapeShellArgs nativeCrates}; do
            cp -r "${realNativeCrates}/crates/$c" "$out/crates/$c"
          done
        '' + writeStubCrate "web");

      iconToolsSrcFor = pkgs:
        let
          stubMembers = builtins.filter (c: c != "icon-tools") workspaceCrates;
        in
        pkgs.runCommand "beamshift-icon-tools-src" { } (''
          mkdir -p "$out/crates"
          cp ${./Cargo.toml} "$out/Cargo.toml"
          cp ${./Cargo.lock} "$out/Cargo.lock"
          cp -r ${./crates/icon-tools} "$out/crates/icon-tools"
        '' + pkgs.lib.concatMapStrings writeStubCrate stubMembers);

      guestSrcFor = pkgs:
        let
          fs = pkgs.lib.fileset;
          realCrates = [
            "actor"
            "confined-fs"
            "contracts"
            "guest-wire"
            "http-range"
            "clipboard-shim"
            "agent-protocol"
            "registry"
            "registry-build"
            "harness"
            "harnesses"
            "agentd"
          ] ++ harnessCrates;
          realGuestCrates = fs.toSource {
            root = ./.;
            fileset = fs.unions ([
              ./Cargo.toml
              ./Cargo.lock
            ] ++ map (c: ./crates + "/${c}") realCrates);
          };
          stubMembers = builtins.filter (c: !(builtins.elem c realCrates)) workspaceCrates;
        in
        pkgs.runCommand "beamshift-guest-src" { } (''
          mkdir -p "$out/crates"
          cp ${realGuestCrates}/Cargo.toml "$out/Cargo.toml"
          cp ${realGuestCrates}/Cargo.lock "$out/Cargo.lock"
          for c in ${pkgs.lib.escapeShellArgs realCrates}; do
            cp -r "${realGuestCrates}/crates/$c" "$out/crates/$c"
          done
        '' + pkgs.lib.concatMapStrings writeStubCrate stubMembers);

      cratesWithoutWebDistFor = pkgs:
        let
          fs = pkgs.lib.fileset;
        in
        fs.difference ./crates (fs.maybeMissing ./crates/web/dist);

      fmtSrcFor = pkgs:
        let
          fs = pkgs.lib.fileset;
        in
        fs.toSource {
          root = ./.;
          fileset = fs.unions [ ./Cargo.toml ./Cargo.lock (cratesWithoutWebDistFor pkgs) ];
        };

      dummyWebDistFor = pkgs: pkgs.runCommand "beamshift-dummy-web-dist" { } ''
        mkdir -p "$out"
        cp "${./crates/web/index.html}" "$out/index.html"
        : > "$out/style.css"
        : > "$out/beamshift_web.js"
        : > "$out/beamshift_web_bg.wasm"
        : > "$out/lucide-sprite.svg"
        : > "$out/lucide-LICENSE"
      '';

      lucideIconNames = nixpkgs.lib.unique (map (icon: icon.lucide_name)
        (builtins.fromJSON (builtins.readFile ./crates/web/lucide-icons.json)).icons);

      beamshiftIconToolsFor = pkgs:
        let
          iconToolsSrc = iconToolsSrcFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          pname = "beamshift-icon-tools";
          version = "0.1.0";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
          ];
          configurePhase = setupCargoEnv pkgs iconToolsSrc;
          buildPhase = ''
            runHook preBuild
            cargo build --offline --frozen --release -p beamshift-icon-tools
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            install -Dm 755 /build/target/release/beamshift-icon-tools "$out/bin/beamshift-icon-tools"
            runHook postInstall
          '';
          meta.mainProgram = "beamshift-icon-tools";
        };

      lucideSpriteFor = pkgs: pkgs.runCommand "beamshift-lucide-sprite" {
        nativeBuildInputs = [ (beamshiftIconToolsFor pkgs) ];
      } ''
        mkdir -p "$out"
        beamshift-icon-tools build-sprite \
          --lucide-source ${lucide-src} \
          --output "$out/lucide-sprite.svg" \
          -- ${pkgs.lib.escapeShellArgs lucideIconNames}
        cp ${lucide-src}/LICENSE "$out/lucide-LICENSE"
      '';

      beamshiftToolsFor = pkgs: [
        pkgs.rustc
        pkgs.cargo
        pkgs.clippy
        pkgs.rustfmt
        pkgs.gcc
        pkgs.lld
        pkgs.python3
        pkgs.wasm-bindgen-cli
        pkgs.tailwindcss_4
      ];

      beamshiftFontsFor = pkgs:
        let
          figtreeVariableTarball = pkgs.fetchurl {
            url = "https://registry.npmjs.org/@fontsource-variable/figtree/-/figtree-5.3.1.tgz";
            hash = "sha256-hOJP2QCnPYTT+4yPkTlepNyRJKaKUALIjl+0aKwjq3s=";
          };
          fontToolsPython = pkgs.python3.withPackages (ps: [
            ps.fonttools
            ps.brotli
          ]);
        in
        pkgs.runCommand "beamshift-fonts" {
          nativeBuildInputs = [
            pkgs.woff2
            fontToolsPython
          ];
        } ''
          mkdir -p "$out"
          work="$(mktemp -d)"
          convert_font() {
            local src="$1"
            local name="$2"
            cp "$src" "$work/$name.ttf"
            woff2_compress "$work/$name.ttf"
            mv "$work/$name.woff2" "$out/$name.woff2"
          }
          python3 -c '
import sys
from fontTools.ttLib import TTFont, newTable
from fontTools.ttLib.tables import ttProgram
font = TTFont(sys.argv[1])
if "gasp" not in font:
    gasp = newTable("gasp")
    gasp.gaspRange = {0xFFFF: 0x000F}
    font["gasp"] = gasp
if "prep" not in font:
    prep = newTable("prep")
    prep.program = ttProgram.Program()
    prep.program.fromAssembly([
        "PUSHW[ ]",
        "511",
        "SCANCTRL[ ]",
        "PUSHB[ ]",
        "4",
        "SCANTYPE[ ]",
    ])
    font["prep"] = prep
    font["maxp"].maxStackElements = max(font["maxp"].maxStackElements, 1)
font.flavor = "woff2"
font.save(sys.argv[2])
' "${pkgs.mona-sans}/share/fonts/truetype/MonaSansVF[wdth,opsz,wght].ttf" "$out/MonaSans.woff2"
          tar -xzf "${figtreeVariableTarball}" -C "$work" \
            package/files/figtree-latin-wght-normal.woff2 \
            package/files/figtree-latin-ext-wght-normal.woff2
          cp "$work/package/files/figtree-latin-wght-normal.woff2" "$out/Figtree-latin.woff2"
          cp "$work/package/files/figtree-latin-ext-wght-normal.woff2" "$out/Figtree-latin-ext.woff2"
          convert_font "${pkgs.nerd-fonts.iosevka-term}/share/fonts/truetype/NerdFonts/IosevkaTerm/IosevkaTermNerdFontMono-Regular.ttf" "IosevkaTermNerdFontMono-Regular"
          convert_font "${pkgs.nerd-fonts.iosevka-term}/share/fonts/truetype/NerdFonts/IosevkaTerm/IosevkaTermNerdFontMono-Medium.ttf" "IosevkaTermNerdFontMono-Medium"
          convert_font "${pkgs.nerd-fonts.iosevka-term}/share/fonts/truetype/NerdFonts/IosevkaTerm/IosevkaTermNerdFontMono-SemiBold.ttf" "IosevkaTermNerdFontMono-SemiBold"
          convert_font "${pkgs.nerd-fonts.iosevka-term}/share/fonts/truetype/NerdFonts/IosevkaTerm/IosevkaTermNerdFontMono-Bold.ttf" "IosevkaTermNerdFontMono-Bold"
        '';

      beamshiftWebDepsFor = pkgs:
        let
          depsSrc = depsSrcFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          pname = "beamshift-web-deps";
          version = "0.1.0";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.lld
            pkgs.zstd
          ];
          configurePhase = setupCargoEnv pkgs depsSrc;
          buildPhase = ''
            runHook preBuild
            cargo build --offline --frozen --release --target wasm32-unknown-unknown -p beamshift-web
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            ${cleanWorkspaceArtifacts}
            ${packTargetCache}
            runHook postInstall
          '';
        };

      beamshiftWebCssFor = pkgs: pkgs.stdenv.mkDerivation {
        pname = "beamshift-web-css";
        version = "0.1.0";
        src = webCssSrcFor pkgs;
        nativeBuildInputs = [ pkgs.tailwindcss_4 ];
        buildPhase = ''
          runHook preBuild
          tailwindcss --cwd crates/web -i style.css -o "$PWD/out.css" --minify
          runHook postBuild
        '';
        installPhase = ''
          runHook preInstall
          mkdir -p "$out"
          cp "$PWD/out.css" "$out/style.css"
          cp crates/web/index.html "$out/index.html"
          runHook postInstall
        '';
      };

      beamshiftWebWasmFor = pkgs:
        let
          webDeps = beamshiftWebDepsFor pkgs;
          webSrc = webWasmSrcFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          pname = "beamshift-web-wasm";
          version = "0.1.0";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          nativeBuildInputs = [
            pkgs.binaryen
            pkgs.cargo
            pkgs.rustc
            pkgs.lld
            pkgs.wasm-bindgen-cli
            pkgs.zstd
          ];
          configurePhase = ''
            ${setupCargoEnv pkgs webSrc}
            ${unpackTargetCache webDeps}
          '';
          buildPhase = ''
            runHook preBuild
            cargo build --offline --frozen --release --target wasm32-unknown-unknown -p beamshift-web
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            mkdir -p "$out"
            wasm-bindgen --target web --no-typescript \
              --out-dir "$out" \
              /build/target/wasm32-unknown-unknown/release/beamshift_web.wasm
            wasm-opt -Oz --all-features --strip-debug --strip-producers \
              "$out/beamshift_web_bg.wasm" -o "$out/beamshift_web_bg.wasm.opt"
            mv "$out/beamshift_web_bg.wasm.opt" "$out/beamshift_web_bg.wasm"
            runHook postInstall
          '';
        };

      beamshiftWebFor = pkgs:
        let
          css = beamshiftWebCssFor pkgs;
          wasm = beamshiftWebWasmFor pkgs;
          lucideSprite = lucideSpriteFor pkgs;
        in
        pkgs.runCommand "beamshift-web-0.1.0" {
          nativeBuildInputs = [
            pkgs.brotli
            pkgs.gzip
          ];
        } ''
          mkdir -p "$out"
          cp "${css}/index.html" "$out/"
          cp "${css}/style.css" "$out/"
          cp "${wasm}/beamshift_web.js" "$out/"
          cp "${wasm}/beamshift_web_bg.wasm" "$out/"
          cp "${lucideSprite}/lucide-sprite.svg" "$out/"
          cp "${lucideSprite}/lucide-LICENSE" "$out/"
          for f in \
            "$out/style.css" \
            "$out/beamshift_web.js" \
            "$out/beamshift_web_bg.wasm" \
            "$out/lucide-sprite.svg" \
            "$out/lucide-LICENSE"; do
            brotli -f -q 11 -o "$f.br" "$f"
            gzip -n -9 -k "$f"
          done
        '';

      sherpaOnnxFor = pkgs:
        (pkgs.sherpa-onnx.override {
          pythonSupport = false;
          websocketSupport = false;
        }).overrideAttrs {
          pname = "sherpa-onnx-beamshift";
          src = sherpa-onnx-src;
        };

      sherpaOnnxLibDirFor = pkgs:
        let
          sherpa = sherpaOnnxFor pkgs;
        in
        pkgs.runCommand "beamshift-sherpa-onnx-libs" { } ''
          mkdir -p "$out/lib"
          ln -s "${sherpa}/lib/"* "$out/lib/"
          ln -s "${pkgs.onnxruntime}/lib/"libonnxruntime* "$out/lib/"
        '';

      beamshiftGuestDepsFor = pkgs:
        let
          depsSrc = depsSrcFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          pname = "beamshift-guest-deps";
          version = "0.1.0";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.zstd
          ];
          configurePhase = setupCargoEnv pkgs depsSrc;
          buildPhase = ''
            runHook preBuild
            cargo build --offline --frozen --release -p beamshift-agentd
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            ${cleanWorkspaceArtifacts}
            ${packTargetCache}
            runHook postInstall
          '';
        };

      beamshiftGuestFor = pkgs:
        let
          guestDeps = beamshiftGuestDepsFor pkgs;
          guestSrc = guestSrcFor pkgs;
          guestBuildHash = shortNixHash "${guestSrc.drvPath}:${guestDeps.drvPath}";
        in
        pkgs.stdenv.mkDerivation {
          pname = "beamshift-guest";
          version = "0.1.0";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          BEAMSHIFT_AGENTD_BUILD_HASH = guestBuildHash;
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.zstd
          ];
          configurePhase = ''
            ${setupCargoEnv pkgs guestSrc}
            ${unpackTargetCache guestDeps}
          '';
          buildPhase = ''
            runHook preBuild
            cargo build --offline --frozen --release -p beamshift-agentd
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            mkdir -p "$out/bin"
            install -m 755 /build/target/release/beamshift-guest "$out/bin/beamshift-guest"
            for tool in \
              beamshift-agentd \
              beamshift-vm-filesd \
              beamshift-mcp-stdio \
              beamshift-board-notify \
              wl-copy \
              wl-paste; do
              ln -s beamshift-guest "$out/bin/$tool"
            done
            runHook postInstall
          '';
          meta.mainProgram = "beamshift-guest";
        };

      beamshiftServerDepsFor = pkgs:
        let
          depsSrc = depsSrcFor pkgs;
          sherpaLibDir = sherpaOnnxLibDirFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          pname = "beamshift-server-deps";
          version = "0.1.0";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          SHERPA_ONNX_LIB_DIR = "${sherpaLibDir}/lib";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.zstd
          ];
          buildInputs = [ sherpaLibDir ];
          configurePhase = setupCargoEnv pkgs depsSrc;
          buildPhase = ''
            runHook preBuild
            cargo build --offline --frozen --release -p beamshift-server
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            ${cleanWorkspaceArtifacts}
            ${packTargetCache}
            runHook postInstall
          '';
        };

      beamshiftServerFor = system: pkgs:
        let
          serverDeps = beamshiftServerDepsFor pkgs;
          nativeSrc = nativeSrcFor pkgs;
          beamshiftWeb = beamshiftWebFor pkgs;
          beamshiftFonts = beamshiftFontsFor pkgs;
          sherpaLibDir = sherpaOnnxLibDirFor pkgs;
          daemonBuildHash = daemonBuildHashFor pkgs;
          agentdBuildHash = guestBuildHashFor pkgs;
          hasVmLib = builtins.hasAttr system agentic-vm.lib.perSystem;
          hasVmPkgs = builtins.hasAttr system agentic-vm.packages;
          hostHarnessManifest = hostHarnessManifestFor system pkgs;
          bakedEnv = {
            BEAMSHIFT_BAKED_VM_FLAKE = if hasVmLib then "${self}" else "${agentic-vm}";
            BEAMSHIFT_BAKED_GIT_BIN = "${pkgs.git}/bin/git";
            BEAMSHIFT_BAKED_FONTS_DIR = "${beamshiftFonts}";
          }
          // pkgs.lib.optionalAttrs hasVmLib {
            BEAMSHIFT_BAKED_VM_FLAKE_ATTR = "beamshift-vm";
            BEAMSHIFT_BAKED_HARNESS_MANIFEST = "${hostHarnessManifest}";
          }
          // pkgs.lib.optionalAttrs hasVmPkgs {
            BEAMSHIFT_BAKED_VM_ATTACH = "${agentic-vm.packages.${system}.isolated-vm-attach}/bin/isolated-vm-attach";
            BEAMSHIFT_BAKED_VM_MANAGER = "${agentic-vm.packages.${system}.isolated-vm-manager}/bin/isolated-vm-manager";
          }
          // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            BEAMSHIFT_BAKED_CHROMIUM_BIN = "${pkgs.chromium}/bin/chromium";
          };
          serverBuildHash = shortNixHash "${nativeSrc.drvPath}:${beamshiftWeb.drvPath}:${sherpaLibDir.drvPath}:${serverDeps.drvPath}:${builtins.toJSON bakedEnv}";
        in
        pkgs.stdenv.mkDerivation ({
          pname = "beamshift";
          version = "0.1.0";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          BEAMSHIFT_WEB_DIST = "${beamshiftWeb}";
          BEAMSHIFT_SERVER_BUILD_HASH = serverBuildHash;
          BEAMSHIFT_DAEMON_BUILD_HASH = daemonBuildHash;
          BEAMSHIFT_AGENTD_BUILD_HASH = agentdBuildHash;
          SHERPA_ONNX_LIB_DIR = "${sherpaLibDir}/lib";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.zstd
          ];
          buildInputs = [ sherpaLibDir ];
          configurePhase = ''
            ${setupCargoEnv pkgs nativeSrc}
            ${unpackTargetCache serverDeps}
          '';
          buildPhase = ''
            runHook preBuild
            cargo build --offline --frozen --release -p beamshift-server
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            mkdir -p "$out/bin"
            install -m 755 /build/target/release/beamshift "$out/bin/beamshift"
            ln -s beamshift "$out/bin/beamshift-server"
            ln -s beamshift "$out/bin/beamshift-ctl"
            ln -s beamshift "$out/bin/beamshift-daemon"
            install -Dm 644 ${lucide-src}/LICENSE "$out/share/licenses/lucide/LICENSE"
            runHook postInstall
          '';
          doInstallCheck = true;
          installCheckPhase = ''
            runHook preInstallCheck
            if head -c 2 "$out/bin/beamshift" | grep -q '^#!'; then
              echo "beamshift must be a native binary, not a shell wrapper" >&2
              exit 1
            fi
            for var in \
              BEAMSHIFT_BAKED_VM_FLAKE \
              BEAMSHIFT_BAKED_VM_FLAKE_ATTR \
              BEAMSHIFT_BAKED_VM_ATTACH \
              BEAMSHIFT_BAKED_VM_MANAGER \
              BEAMSHIFT_BAKED_GIT_BIN \
              BEAMSHIFT_BAKED_FONTS_DIR \
              BEAMSHIFT_BAKED_HARNESS_MANIFEST \
              BEAMSHIFT_BAKED_CHROMIUM_BIN; do
              val="''${!var-}"
              if [ -n "$val" ]; then
                grep -aFq -- "$val" "$out/bin/beamshift" || {
                  echo "missing baked path $var=$val in $out/bin/beamshift" >&2
                  exit 1
                }
              fi
            done
            runHook postInstallCheck
          '';
          meta.mainProgram = "beamshift";
        } // bakedEnv);

      beamshiftVmFor = system: pkgs:
        let
          guest = beamshiftGuestFor pkgs;
          vmLib = agentic-vm.lib.perSystem.${system};
          jsonFormat = pkgs.formats.json { };
          clipboardConfigFile = "beamshift-clipboard.json";
          mcpConfigFile = "beamshift-mcp.json";
          ccMcpConfigFile = "beamshift-cc-mcp.json";
          agentdConfigFile = "beamshift-agentd.json";
          beamshiftCcMcpConfig = jsonFormat.generate ccMcpConfigFile {
            mcpServers.beamshift.command = "beamshift-mcp-stdio";
          };
          beamshiftAgyPluginJson = jsonFormat.generate "beamshift-agy-plugin.json" {
            name = "beamshift";
            displayName = "beamshift";
            description = "Beamshift project board MCP server.";
          };
          beamshiftAgyMcpConfigJson = jsonFormat.generate "beamshift-agy-mcp-config.json" {
            mcpServers.beamshift.command = "beamshift-mcp-stdio";
          };
          beamshiftAgyHooksJson = jsonFormat.generate "beamshift-agy-hooks.json" {
            board-notifications = {
              SessionStart = [
                {
                  type = "command";
                  command = "beamshift-board-notify agy-hook";
                  timeout = 5;
                }
              ];
              PreInvocation = [
                {
                  type = "command";
                  command = "beamshift-board-notify agy-hook";
                  timeout = 5;
                }
              ];
              Stop = [
                {
                  type = "command";
                  command = "beamshift-board-notify agy-hook";
                  timeout = 5;
                }
              ];
            };
          };
          beamshiftAgyMcpPlugin = pkgs.runCommand "beamshift-agy-mcp-plugin" { } ''
            mkdir -p "$out"
            cp "${beamshiftAgyPluginJson}" "$out/plugin.json"
            cp "${beamshiftAgyMcpConfigJson}" "$out/mcp_config.json"
            cp "${beamshiftAgyHooksJson}" "$out/hooks.json"
          '';
          beamshiftCcBoardPluginJson = jsonFormat.generate "beamshift-cc-board-plugin.json" {
            name = "beamshift-board";
            version = "0.1.0";
            description = "Delivers debounced Beamshift project board updates into the session chat history.";
            author.name = "beamshift";
          };
          beamshiftCcBoardHooksJson = jsonFormat.generate "beamshift-cc-board-hooks.json" {
            description = "Watches debounced Beamshift board events and delivers relevant updates to the session.";
            modules = [ "./register.ts" ];
          };
          beamshiftCcBoardPlugin = pkgs.runCommand "beamshift-cc-board-plugin" { } ''
            mkdir -p "$out/.claude-plugin" "$out/hooks"
            cp "${beamshiftCcBoardPluginJson}" "$out/.claude-plugin/plugin.json"
            cp "${beamshiftCcBoardHooksJson}" "$out/hooks/hooks.json"
            cp "${./guest/cc-board-plugin/hooks/register.ts}" "$out/hooks/register.ts"
          '';
          beamshiftPiBoardExtension = ./guest/pi-board/beamshift-board.ts;
          guestHostFiles = {
            clipboard = {
              envVar = "BEAMSHIFT_CLIPBOARD_HOST_FILE";
              fileName = clipboardConfigFile;
            };
            agentd = {
              envVar = "BEAMSHIFT_AGENTD_HOST_FILE";
              fileName = agentdConfigFile;
            };
            mcp = {
              envVar = "BEAMSHIFT_MCP_HOST_FILE";
              fileName = mcpConfigFile;
            };
          };
          copyHostFileScript = pkgs.lib.concatMapStringsSep "\n"
            (spec: ''
              if [ -n "''${${spec.envVar}-}" ] && [ -r "''${${spec.envVar}}" ]; then
                cp "''${${spec.envVar}}" "$DATA_DIR/${spec.fileName}"
                chmod 600 "$DATA_DIR/${spec.fileName}"
              fi
            '')
            (builtins.attrValues guestHostFiles);
          guestHostFilesLaunchExt = pkgs.writeShellApplication {
            name = "beamshift-guest-host-files-launch";
            runtimeInputs = [ pkgs.coreutils pkgs.jq ];
            text = ''
              VM_DIR="$2"
              DATA_DIR="$3"
              if [ -n "''${BEAMSHIFT_VM_ID_FILE-}" ]; then
                _vm_id="$(basename -- "$VM_DIR")"
                if ( export LC_ALL=C; [[ "$_vm_id" =~ ^[A-Za-z0-9_][A-Za-z0-9_-]{0,63}$ ]] ); then
                  _vm_id_parent="$(dirname -- "$BEAMSHIFT_VM_ID_FILE")"
                  if [ ! -L "$BEAMSHIFT_VM_ID_FILE" ] && [ ! -d "$BEAMSHIFT_VM_ID_FILE" ] && [ ! -L "$_vm_id_parent" ] && [ -d "$_vm_id_parent" ]; then
                    _vm_id_tmp=""
                    _cleanup_vm_id_tmp() {
                      if [ -n "$_vm_id_tmp" ]; then
                        rm -f -- "$_vm_id_tmp"
                      fi
                    }
                    trap _cleanup_vm_id_tmp EXIT
                    _vm_id_tmp="$(mktemp "$_vm_id_parent/.vm-id.XXXXXX")"
                    chmod 600 -- "$_vm_id_tmp"
                    printf '%s\n' "$_vm_id" > "$_vm_id_tmp"
                    mv -fT -- "$_vm_id_tmp" "$BEAMSHIFT_VM_ID_FILE"
                    _vm_id_tmp=""
                    trap - EXIT
                  else
                    echo "beamshift-guest-host-files-launch: refusing BEAMSHIFT_VM_ID_FILE with invalid parent, directory, or symlink target" >&2
                    exit 1
                  fi
                else
                  echo "beamshift-guest-host-files-launch: refusing invalid VM id from VM_DIR" >&2
                  exit 1
                fi
              fi
              emit() {
                local IFS=$'\t'
                echo "$*"
              }
              ${copyHostFileScript}
              if [ -n "''${${guestHostFiles.mcp.envVar}-}" ] && [ -r "''${${guestHostFiles.mcp.envVar}}" ]; then
                cp "${beamshiftCcMcpConfig}" "$DATA_DIR/${ccMcpConfigFile}"
                chmod 644 "$DATA_DIR/${ccMcpConfigFile}"

                emit rule ro "$HOME/.gemini/config/plugins/beamshift" "${beamshiftAgyMcpPlugin}"

                PI_AGENT_DIR="''${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}"
                PI_HOST_MCP="$PI_AGENT_DIR/mcp.json"
                PI_MERGED_MCP="$DATA_DIR/pi-mcp.json"
                PI_BEAMSHIFT_ENTRY='{"beamshift":{"command":"beamshift-mcp-stdio","exposure":"direct","description":"Beamshift project board tools"}}'
                if [ "''${BEAMSHIFT_HEADLESS_ISOLATE_MOUNTS-}" = "1" ]; then
                  jq -n --argjson entry "$PI_BEAMSHIFT_ENTRY" '{mcpServers: $entry}' > "$PI_MERGED_MCP"
                elif [ -r "$PI_HOST_MCP" ]; then
                  if jq -e 'type == "object" and ((.mcpServers == null) or (.mcpServers | type == "object"))' "$PI_HOST_MCP" >/dev/null 2>&1; then
                    jq --argjson entry "$PI_BEAMSHIFT_ENTRY" \
                      '.mcpServers = ((.mcpServers // {}) + $entry)' \
                      "$PI_HOST_MCP" > "$PI_MERGED_MCP"
                  else
                    echo "beamshift-guest-host-files-launch: ignoring malformed $PI_HOST_MCP (expected object with object .mcpServers)" >&2
                    jq -n --argjson entry "$PI_BEAMSHIFT_ENTRY" '{mcpServers: $entry}' > "$PI_MERGED_MCP"
                  fi
                else
                  jq -n --argjson entry "$PI_BEAMSHIFT_ENTRY" '{mcpServers: $entry}' > "$PI_MERGED_MCP"
                fi
                chmod 600 "$PI_MERGED_MCP"
                emit rule ro "$PI_AGENT_DIR/mcp.json" "$PI_MERGED_MCP"
                emit rule ro "$PI_AGENT_DIR/extensions/beamshift-board.ts" "${beamshiftPiBoardExtension}"
              fi
            '';
          };
          gitRepoLaunchExt = pkgs.writeShellApplication {
            name = "beamshift-git-repo-launch";
            runtimeInputs = [ ];
            text = ''
              if [ -n "''${BEAMSHIFT_GIT_REPO_DIR-}" ] && [ -d "$BEAMSHIFT_GIT_REPO_DIR" ]; then
                printf 'share\t%s\t%s\trw\n' "$BEAMSHIFT_GIT_REPO_DIR" "$BEAMSHIFT_GIT_REPO_DIR"
                if [ -d "$BEAMSHIFT_GIT_REPO_DIR/hooks" ]; then
                  printf 'rule\tro\t%s/hooks\t%s/hooks\n' "$BEAMSHIFT_GIT_REPO_DIR" "$BEAMSHIFT_GIT_REPO_DIR"
                fi
                if [ -f "$BEAMSHIFT_GIT_REPO_DIR/config" ]; then
                  printf 'rule\tro\t%s/config\t%s/config\n' "$BEAMSHIFT_GIT_REPO_DIR" "$BEAMSHIFT_GIT_REPO_DIR"
                fi
              fi
            '';
          };
          managerLaunchExt = pkgs.writeShellApplication {
            name = "beamshift-manager-launch";
            runtimeInputs = [ pkgs.coreutils ];
            text = ''
              LAUNCH_CWD="''${1-}"
              LAUNCH_CWD_REAL=""
              if [ -n "$LAUNCH_CWD" ]; then
                LAUNCH_CWD_REAL="$(realpath -m -- "$LAUNCH_CWD")"
              fi
              emit_ro_share() {
                local path="$1"
                local mount_point="$2"
                case "$path$mount_point" in
                  *$'\t'*|*$'\n'*|*$'\r'*)
                    echo "beamshift-manager-launch: refusing mount path with control characters for $mount_point" >&2
                    return 1
                    ;;
                esac
                printf 'share\t%s\t%s\tro\n' "$path" "$mount_point"
              }
              emit_rw_share() {
                local path="$1"
                local mount_point="$2"
                case "$path$mount_point" in
                  *$'\t'*|*$'\n'*|*$'\r'*)
                    echo "beamshift-manager-launch: refusing mount path with control characters for $mount_point" >&2
                    return 1
                    ;;
                esac
                printf 'share\t%s\t%s\trw\n' "$path" "$mount_point"
              }
              emit_rw_rule() {
                local dst="$1"
                local src="$2"
                case "$dst$src" in
                  *$'\t'*|*$'\n'*|*$'\r'*)
                    echo "beamshift-manager-launch: refusing rule path with control characters" >&2
                    return 1
                    ;;
                esac
                printf 'rule\trw\t%s\t%s\n' "$dst" "$src"
              }
              if [ -n "''${BEAMSHIFT_MANAGER_GIT_DIR-}" ] && [ -d "$BEAMSHIFT_MANAGER_GIT_DIR" ]; then
                emit_ro_share "$BEAMSHIFT_MANAGER_GIT_DIR" /repo.git
              fi
              if [ -n "''${BEAMSHIFT_MANAGER_PROJECT_DIR-}" ] && [ -d "$BEAMSHIFT_MANAGER_PROJECT_DIR" ]; then
                emit_ro_share "$BEAMSHIFT_MANAGER_PROJECT_DIR" /project
              fi
              if [ -n "''${BEAMSHIFT_CODING_PROJECT_DIR-}" ] && [ -d "$BEAMSHIFT_CODING_PROJECT_DIR" ]; then
                _coding_project_real="$(realpath -m -- "$BEAMSHIFT_CODING_PROJECT_DIR")"
                if [ -z "$LAUNCH_CWD_REAL" ] || [ "$_coding_project_real" != "$LAUNCH_CWD_REAL" ]; then
                  emit_rw_share "$BEAMSHIFT_CODING_PROJECT_DIR" "$BEAMSHIFT_CODING_PROJECT_DIR"
                fi
              fi
              if [ -n "''${BEAMSHIFT_CODING_ATTACHMENTS_DIR-}" ] && [ ! -L "$BEAMSHIFT_CODING_ATTACHMENTS_DIR" ] && [ -d "$BEAMSHIFT_CODING_ATTACHMENTS_DIR" ]; then
                emit_ro_share "$BEAMSHIFT_CODING_ATTACHMENTS_DIR" "$BEAMSHIFT_CODING_ATTACHMENTS_DIR"
              fi
              if [ -n "''${BEAMSHIFT_MANAGER_SESSION_DIR-}" ] && [ -d "$BEAMSHIFT_MANAGER_SESSION_DIR" ]; then
                emit_rw_share "$BEAMSHIFT_MANAGER_SESSION_DIR" "$BEAMSHIFT_MANAGER_SESSION_DIR"
              fi
              if [ -n "''${BEAMSHIFT_IMPORT_SHARE_SRC-}" ] || [ -n "''${BEAMSHIFT_IMPORT_SHARE_DST-}" ]; then
                if [ -z "''${BEAMSHIFT_IMPORT_SHARE_SRC-}" ] || [ -z "''${BEAMSHIFT_IMPORT_SHARE_DST-}" ]; then
                  echo "beamshift-manager-launch: incomplete BEAMSHIFT_IMPORT_SHARE env" >&2
                  exit 1
                fi
                case "$BEAMSHIFT_IMPORT_SHARE_DST" in
                  /*) ;;
                  *)
                    echo "beamshift-manager-launch: BEAMSHIFT_IMPORT_SHARE_DST must be absolute" >&2
                    exit 1
                    ;;
                esac
                if [ -L "$BEAMSHIFT_IMPORT_SHARE_SRC" ] || [ ! -d "$BEAMSHIFT_IMPORT_SHARE_SRC" ]; then
                  echo "beamshift-manager-launch: BEAMSHIFT_IMPORT_SHARE_SRC is missing or not a real directory" >&2
                  exit 1
                fi
                _import_share_src_real="$(realpath -m -- "$BEAMSHIFT_IMPORT_SHARE_SRC")"
                if [ -z "$LAUNCH_CWD_REAL" ] || [ "$_import_share_src_real" != "$LAUNCH_CWD_REAL" ] || [ "$BEAMSHIFT_IMPORT_SHARE_DST" != "$LAUNCH_CWD_REAL" ]; then
                  emit_rw_share "$BEAMSHIFT_IMPORT_SHARE_SRC" "$BEAMSHIFT_IMPORT_SHARE_DST"
                fi
              fi
              if [ -n "''${BEAMSHIFT_IMPORT_RULE_COUNT-}" ]; then
                case "$BEAMSHIFT_IMPORT_RULE_COUNT" in
                  ""|0|*[!0-9]*)
                    echo "beamshift-manager-launch: invalid BEAMSHIFT_IMPORT_RULE_COUNT" >&2
                    exit 1
                    ;;
                esac
                i=0
                while [ "$i" -lt "$BEAMSHIFT_IMPORT_RULE_COUNT" ]; do
                  dst_var="BEAMSHIFT_IMPORT_RULE_DST_$i"
                  src_var="BEAMSHIFT_IMPORT_RULE_SRC_$i"
                  dst="''${!dst_var-}"
                  src="''${!src_var-}"
                  if [ -z "$dst" ] || [ -z "$src" ]; then
                    echo "beamshift-manager-launch: missing BEAMSHIFT_IMPORT_RULE entry $i" >&2
                    exit 1
                  fi
                  case "$dst" in
                    /*) ;;
                    *)
                      echo "beamshift-manager-launch: BEAMSHIFT_IMPORT_RULE_DST_$i must be absolute" >&2
                      exit 1
                      ;;
                  esac
                  if [ -L "$src" ] || { [ ! -f "$src" ] && [ ! -d "$src" ]; }; then
                    echo "beamshift-manager-launch: BEAMSHIFT_IMPORT_RULE_SRC_$i is missing or invalid" >&2
                    exit 1
                  fi
                  emit_rw_rule "$dst" "$src"
                  i=$((i + 1))
                done
              fi
            '';
          };
          clipboardGuestModule = { config, lib, ... }:
            let
              runtimeDir = config.isolatedVm.runtimeDir;
              clipboardConfigPath = "${runtimeDir}/${clipboardConfigFile}";
            in
            {
              environment.systemPackages = [ guest ];
              environment.variables = {
                WAYLAND_DISPLAY = lib.mkForce "beamshift";
                CLAUDE_CODE_NO_FLICKER = "1";
                BEAMSHIFT_CLIPBOARD_CONFIG = clipboardConfigPath;
              };
              systemd.services.beamshift-vm-filesd = {
                description = "Beamshift VM file streaming daemon";
                wantedBy = [ "multi-user.target" ];
                after = [ "isolated-vm-setup.service" "isolated-vm-voidport.service" "network.target" ];
                requires = [ "isolated-vm-voidport.service" ];
                unitConfig.ConditionPathExists = clipboardConfigPath;
                environment = {
                  HOME = "/root";
                  BEAMSHIFT_CLIPBOARD_CONFIG = clipboardConfigPath;
                };
                serviceConfig = {
                  ExecStart = "${guest}/bin/beamshift-vm-filesd";
                  Restart = "always";
                  RestartSec = "2s";
                };
              };
            };
          agentdGuestModule = { config, lib, pkgs, ... }:
            let
              runtimeDir = config.isolatedVm.runtimeDir;
              agentdConfigPath = "${runtimeDir}/${agentdConfigFile}";
              setupServices = map (name: "${name}.service") (
                builtins.filter
                  (name: lib.hasPrefix "agentic-vm-" name && lib.hasSuffix "-setup" name)
                  (builtins.attrNames config.systemd.services)
              );
              guestHarnessManifest = (pkgs.formats.json { }).generate "beamshift-guest-harness-manifest.json" {
                packages = manifestPackagesFrom lib true config.environment.systemPackages;
              };
            in
            {
              environment.systemPackages = [ guest ];
              systemd.services.beamshift-agentd = {
                description = "Beamshift VM agent harness daemon";
                wantedBy = [ "multi-user.target" ];
                after = [
                  "isolated-vm-setup.service"
                  "isolated-vm-voidport.service"
                  "agentic-vm-render-prompt.service"
                  "network.target"
                ] ++ setupServices;
                wants = [ "agentic-vm-render-prompt.service" ];
                requires = [
                  "isolated-vm-setup.service"
                  "isolated-vm-voidport.service"
                ];
                unitConfig.ConditionPathExists = agentdConfigPath;
                environment = {
                  HOME = "/root";
                  PATH = lib.mkForce "/run/wrappers/bin:/run/current-system/sw/bin";
                  IS_SANDBOX = "1";
                  CLAUDE_CODE_SANDBOXED = "1";
                  BEAMSHIFT_AGENTD_CONFIG = agentdConfigPath;
                  BEAMSHIFT_CLIPBOARD_CONFIG = "${runtimeDir}/${clipboardConfigFile}";
                  BEAMSHIFT_MCP_CONFIG = "${runtimeDir}/${mcpConfigFile}";
                  BEAMSHIFT_CC_MCP_CONFIG = "${runtimeDir}/${ccMcpConfigFile}";
                  BEAMSHIFT_HARNESS_MANIFEST = "${guestHarnessManifest}";
                }
                // lib.optionalAttrs (config.agenticVm.harnesses ? agy) {
                  AGY_CLI_FORCE_FILE_TOKEN_STORAGE = "1";
                }
                // lib.optionalAttrs (config.agenticVm.harnesses ? cc) {
                  CLAUDE_CODE_PLUGIN_DIRS = "${beamshiftCcBoardPlugin}";
                };
                serviceConfig = {
                  EnvironmentFile = config.isolatedVm.envFile;
                  ExecStart = "${guest}/bin/beamshift-agentd serve";
                  Restart = "always";
                  RestartSec = "2s";
                };
              };
            };
          beamshiftPromptGuestModule = { config, lib, ... }:
            let
              basePrompt = import "${agentic-vm}/common/prompt.nix" {
                inherit lib;
                mountProject = config.isolatedVm.project.mount;
                writableStore = config.isolatedVm.writableStore;
                enableNix = config.nix.enable;
                enableGit = config.isolatedVm.git.enable;
              };
              basePromptLines = lib.splitString "\n" basePrompt;
              filteredBasePrompt = lib.concatStringsSep "\n" (
                lib.filter (line: !(lib.hasPrefix "- `xdg-open` " line)) basePromptLines
              );
            in
            {
              agenticVm.basePrompt = filteredBasePrompt;
              agenticVm.extraPrompt = ''
                # Beamshift environment

                This microVM runs inside Beamshift, a web-based workspace the user accesses from a browser on desktop or mobile (not necessarily sitting at the host desktop).

                - Never run `xdg-open` or open files or links on the host with `hostdo`. Opening a window on the host machine does not reach a user on another device or phone.
                - To show the user an HTML draft, image, document, or project file, print its full path or a clickable `file://` link directly in chat or terminal output. Beamshift opens clicked paths as in-browser previews.
                - Clipboard tools (`wl-copy`, `wl-paste`) and file transfers go through Beamshift's browser bridge.
                - Use `hostdo` only for commands that must run on the host (such as `git push` or host administration), never to launch a host browser.
                - When this VM belongs to a project, the `beamshift` MCP server exposes that project's Board tools. Use it to inspect task details, reply to existing task comment threads, attach verification evidence, open clarifying requests, and move manual tasks through your permitted statuses (mark finished subtasks `done` so their parent task can move to `in_review`; top-level tasks stop at `in_review` for the user).
              '';
            };
          mcpGuestModule = { config, lib, pkgs, ... }:
            let
              mcpConfigPath = "${config.isolatedVm.runtimeDir}/${mcpConfigFile}";
              hasCc = builtins.hasAttr "cc" vmLib.harnesses;
              hasAgy = builtins.hasAttr "agy" vmLib.harnesses;
              agyBashEnvScript = pkgs.replaceVars ./guest/agy-board-bash-env.sh {
                notifyBin = "${guest}/bin/beamshift-board-notify";
              };
              ccCfg = config.agenticVm.cc;
              ccVmHostPlugin = pkgs.runCommand "beamshift-cc-vm-host-plugin" { } ''
                cp -r ${agentic-vm}/harnesses/cc/vm-host $out
                chmod -R u+w $out
                cp -r ${config.isolatedVm.reportLibrary} $out/hooks/report
              '';
              ccEntrypoint = pkgs.writeShellApplication {
                name = "beamshift-cc-entrypoint";
                runtimeInputs = [ pkgs.coreutils ];
                text = builtins.readFile "${agentic-vm}/harnesses/cc/entrypoint.sh";
              };
              ccStart = pkgs.writeShellScript "beamshift-cc" ''
                plugin_dirs="${ccVmHostPlugin}"
                mcp_args=()
                if [ -r "${mcpConfigPath}" ]; then
                  plugin_dirs="${ccVmHostPlugin}:${beamshiftCcBoardPlugin}"
                  mcp_args=(--mcp-config "${beamshiftCcMcpConfig}")
                fi
                export CLAUDE_CODE_PLUGIN_DIRS="$plugin_dirs''${CLAUDE_CODE_PLUGIN_DIRS:+:$CLAUDE_CODE_PLUGIN_DIRS}"
                exec ${lib.getExe ccEntrypoint} ${lib.getExe ccCfg.package} ${config.agenticVm.promptFile} \
                  --dangerously-skip-permissions "''${mcp_args[@]}" "$@"
              '';
            in
            {
              environment.variables = {
                BEAMSHIFT_MCP_CONFIG = mcpConfigPath;
              }
              // lib.optionalAttrs hasAgy {
                AGY_CLI_FORCE_FILE_TOKEN_STORAGE = "1";
                BASH_ENV = "${agyBashEnvScript}";
              };
              systemd.services.beamshift-board-notifyd = {
                description = "Beamshift board notification daemon";
                wantedBy = [ "multi-user.target" ];
                after = [ "isolated-vm-setup.service" "isolated-vm-voidport.service" "network.target" ];
                requires = [ "isolated-vm-voidport.service" ];
                unitConfig.ConditionPathExists = mcpConfigPath;
                environment = {
                  HOME = "/root";
                  PATH = lib.mkForce "/run/wrappers/bin:/run/current-system/sw/bin";
                  BEAMSHIFT_MCP_CONFIG = mcpConfigPath;
                }
                // lib.optionalAttrs hasAgy {
                  AGY_CLI_FORCE_FILE_TOKEN_STORAGE = "1";
                };
                serviceConfig = {
                  ExecStart = "${guest}/bin/beamshift-board-notify daemon --out-dir /run/beamshift-board-events";
                  RuntimeDirectory = "beamshift-board-events";
                  RuntimeDirectoryMode = "0755";
                  Restart = "on-failure";
                  RestartSec = "2s";
                };
              };
            }
            // lib.optionalAttrs hasCc {
              agenticVm.harnesses.cc.command = lib.mkForce ccStart;
            };
          agenticNixpkgs = import agentic-vm.inputs.nixpkgs { inherit system; };
          harnessPkgs = beamshiftHarnessPkgsFor system;
          harnessNames = builtins.attrNames vmLib.harnesses;
          hasAgy = builtins.elem "agy" harnessNames;
          supportedIsolatedHarnesses = [
            "agy"
            "cc"
            "codex"
            "pi"
          ];
          unsupportedHarnesses = builtins.filter
            (name: !(builtins.elem name supportedIsolatedHarnesses))
            harnessNames;
          harnessDefs =
            if unsupportedHarnesses != [ ] then
              throw "beamshift headless isolation missing handler for upstream harness(es): ${builtins.concatStringsSep ", " unsupportedHarnesses}"
            else
              map (name: import "${agentic-vm}/harnesses/${name}" { pkgs = agenticNixpkgs; }) harnessNames;
          agyAuthLaunchExt = pkgs.writeShellApplication {
            name = "beamshift-agy-auth-launch";
            runtimeInputs = [ ];
            text = ''
              STATE_DIR="$HOME/.gemini/antigravity-cli"
              emit() {
                local IFS=$'\t'
                echo "$*"
              }
              for name in \
                antigravity-oauth-token \
                antigravity-oauth-token-unified \
                antigravity-oauth-token-unified-session; do
                if [ -L "$STATE_DIR/$name" ]; then
                  echo "beamshift-agy-auth-launch: hiding symlinked token file $STATE_DIR/$name" >&2
                  emit rule hidden "$STATE_DIR/$name"
                elif [ -f "$STATE_DIR/$name" ]; then
                  emit rule rw "$STATE_DIR/$name" "$STATE_DIR/$name"
                else
                  emit rule hidden "$STATE_DIR/$name"
                fi
              done
            '';
          };
          rawLaunchExtensions =
            pkgs.lib.catAttrs "launchExtension" harnessDefs
            ++ pkgs.lib.optional hasAgy agyAuthLaunchExt
            ++ [
              guestHostFilesLaunchExt
              gitRepoLaunchExt
              managerLaunchExt
            ];
          expectedHarnessesArg = builtins.concatStringsSep "," harnessNames;
          combinedLaunchExtension = pkgs.writeShellApplication {
            name = "beamshift-vm-launch-ext";
            runtimeInputs = [ pkgs.python3 ];
            text = ''
              DATA_DIR="$3"
              if [ "''${BEAMSHIFT_HEADLESS_ISOLATE_MOUNTS-}" != "1" ]; then
                {
              ${pkgs.lib.concatMapStrings (ext: ''
                  ${pkgs.lib.getExe ext} "$@"
              '') rawLaunchExtensions}
                } | python3 ${./guest/headless-isolation-filter.py} --dedup-only
              else
                {
              ${pkgs.lib.concatMapStrings (ext: ''
                  ${pkgs.lib.getExe ext} "$@"
              '') rawLaunchExtensions}
                } | python3 ${./guest/headless-isolation-filter.py} "$DATA_DIR" --expected-harnesses "${expectedHarnessesArg}"
              fi
            '';
          };
        in
        (vmLib.toolset.stack {
          name = "beamshift-agentic-vm";
          specialArgs = {
            inherit harnessPkgs;
          };
          guestModules = [
            "${agentic-vm}/common/guest.nix"
            { agenticVm.entrypoint = null; }
          ]
          ++ pkgs.lib.concatMap (def: def.guestModules) harnessDefs
          ++ [
            clipboardGuestModule
            agentdGuestModule
            beamshiftPromptGuestModule
            mcpGuestModule
          ];
          launchExtension = combinedLaunchExtension;
        }).launcher;

      beamshiftCheckWebDepsFor = pkgs:
        let
          depsSrc = depsSrcFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          name = "beamshift-check-web-deps";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.lld
            pkgs.zstd
          ];
          configurePhase = setupCargoEnv pkgs depsSrc;
          buildPhase = ''
            runHook preBuild
            cargo clippy --offline --frozen --target wasm32-unknown-unknown -p beamshift-web -p beamshift-contracts -- -D warnings
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            ${cleanWorkspaceArtifacts}
            ${packTargetCache}
            runHook postInstall
          '';
        };

      beamshiftCheckWorkspaceDepsFor = pkgs:
        let
          depsSrc = depsSrcFor pkgs;
          sherpaLibDir = sherpaOnnxLibDirFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          name = "beamshift-check-workspace-deps";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          SHERPA_ONNX_LIB_DIR = "${sherpaLibDir}/lib";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.zstd
          ];
          buildInputs = [ sherpaLibDir ];
          configurePhase = setupCargoEnv pkgs depsSrc;
          buildPhase = ''
            runHook preBuild
            cargo clippy --offline --frozen --workspace --exclude beamshift-web --all-targets -- -D warnings
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            ${cleanWorkspaceArtifacts}
            ${packTargetCache}
            runHook postInstall
          '';
        };

      beamshiftFmtCheckFor = pkgs: pkgs.stdenv.mkDerivation {
        name = "beamshift-check-fmt";
        src = fmtSrcFor pkgs;
        nativeBuildInputs = [ pkgs.cargo pkgs.rustfmt ];
        buildPhase = ''
          runHook preBuild
          cargo fmt --all --check
          runHook postBuild
        '';
        installPhase = ''
          mkdir -p "$out"
        '';
      };

      noHandDrawnSvgIconsCheckFor = pkgs:
        let
          fs = pkgs.lib.fileset;
          crates = fs.toSource {
            root = ./.;
            fileset = cratesWithoutWebDistFor pkgs;
          };
        in
        pkgs.runCommand "beamshift-check-no-hand-drawn-svg-icons" {
          nativeBuildInputs = [ (beamshiftIconToolsFor pkgs) ];
        } ''
          beamshift-icon-tools check-no-hand-drawn-svg-icons ${crates}/crates
          mkdir -p "$out"
        '';

      cssHygieneCheckFor = pkgs:
        let
          fs = pkgs.lib.fileset;
          webSrc = fs.toSource {
            root = ./.;
            fileset = fs.difference ./crates/web (fs.maybeMissing ./crates/web/dist);
          };
        in
        pkgs.runCommand "beamshift-check-css-hygiene" {
          nativeBuildInputs = [ (beamshiftIconToolsFor pkgs) ];
        } ''
          beamshift-icon-tools check-css-hygiene ${webSrc}/crates/web
          mkdir -p "$out"
        '';

      beamshiftGitHooksFor = pkgs:
        pkgs.runCommand "beamshift-githooks" { } ''
          mkdir -p "$out"
          cp ${./scripts/migration_parser.py} "$out/migration_parser.py"
          cp ${./scripts/check_migration_immutability.py} "$out/check_migration_immutability.py"
          chmod 0644 "$out/migration_parser.py" "$out/check_migration_immutability.py"
          cat > "$out/pre-commit" <<'EOF'
          #!/bin/sh
          # SPDX-License-Identifier: AGPL-3.0-only
          set -eu

          REPO_ROOT="$(git rev-parse --show-toplevel)"
          MIGRATIONS_FILE="crates/store/src/migrations.rs"
          FORWARD_DIR="crates/store/src/forward_migrations"

          staged="$(git -C "$REPO_ROOT" diff --cached --no-renames --name-only -- "$MIGRATIONS_FILE" "$FORWARD_DIR")"
          if [ -z "$staged" ]; then
              exit 0
          fi

          PYTHONDONTWRITEBYTECODE=1 exec ${pkgs.python3}/bin/python3 -BsE "@out@/check_migration_immutability.py" --staged
          EOF
          substituteInPlace "$out/pre-commit" --replace-fail '@out@' "$out"
          chmod 0755 "$out/pre-commit"
        '';

      migrationImmutabilityCheckFor = pkgs:
        let
          fs = pkgs.lib.fileset;
          gitHooks = beamshiftGitHooksFor pkgs;
          migrationCheckSrc = fs.toSource {
            root = ./.;
            fileset = fs.unions [
              ./.githooks/pre-commit
              ./scripts/migration_parser.py
              ./scripts/check_migration_immutability.py
              ./scripts/test_migration_immutability.py
              ./crates/store/src/migrations.rs
              ./crates/store/src/forward_migrations
            ];
          };
        in
        pkgs.runCommand "beamshift-check-migration-immutability" {
          nativeBuildInputs = [
            pkgs.git
            pkgs.python3
          ];
        } ''
          export PYTHONDONTWRITEBYTECODE=1
          export BEAMSHIFT_NIX_GITHOOKS_DIR="${gitHooks}"
          test -x "${gitHooks}/pre-commit"
          python3 -BsE ${migrationCheckSrc}/scripts/check_migration_immutability.py \
            --file ${migrationCheckSrc}/crates/store/src/migrations.rs
          python3 -BsE ${migrationCheckSrc}/scripts/test_migration_immutability.py -v
          mkdir -p "$out"
        '';

      rustFileSizeCheckFor = pkgs:
        let
          fs = pkgs.lib.fileset;
          rustCrates = fs.intersection
            (cratesWithoutWebDistFor pkgs)
            (fs.fileFilter (file: file.hasExt "rs" || file.type == "symlink") ./crates);
          rustFileSizeCheckSrc = fs.toSource {
            root = ./.;
            fileset = fs.unions [
              rustCrates
              ./scripts/check_rust_file_sizes.py
              ./scripts/test_rust_file_sizes.py
              ./scripts/rust_file_size_exemptions.json
            ];
          };
        in
        pkgs.runCommand "beamshift-check-rust-file-sizes" {
          nativeBuildInputs = [ pkgs.python3 ];
        } ''
          export PYTHONDONTWRITEBYTECODE=1
          cd "${rustFileSizeCheckSrc}"
          ${pkgs.python3}/bin/python3 -BsE scripts/check_rust_file_sizes.py \
            --root . \
            --exemptions scripts/rust_file_size_exemptions.json
          ${pkgs.python3}/bin/python3 -BsE scripts/test_rust_file_sizes.py -v
          mkdir -p "$out"
        '';

      beamshiftClippyWebCheckFor = pkgs:
        let
          deps = beamshiftCheckWebDepsFor pkgs;
          webSrc = webWasmSrcFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          name = "beamshift-check-clippy-web";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.lld
            pkgs.zstd
          ];
          configurePhase = ''
            ${setupCargoEnv pkgs webSrc}
            ${unpackTargetCache deps}
          '';
          buildPhase = ''
            runHook preBuild
            cargo clippy --offline --frozen --target wasm32-unknown-unknown -p beamshift-web -p beamshift-contracts -- -D warnings
            runHook postBuild
          '';
          installPhase = ''
            mkdir -p "$out"
          '';
        };

      beamshiftTestDepsFor = pkgs:
        let
          depsSrc = depsSrcFor pkgs;
          sherpaLibDir = sherpaOnnxLibDirFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          name = "beamshift-test-deps";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          SHERPA_ONNX_LIB_DIR = "${sherpaLibDir}/lib";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.zstd
          ];
          buildInputs = [ sherpaLibDir ];
          configurePhase = setupCargoEnv pkgs depsSrc;
          buildPhase = ''
            runHook preBuild
            cargo test --offline --frozen --no-run --workspace --exclude beamshift-web
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            ${cleanWorkspaceArtifacts}
            ${packTargetCache}
            runHook postInstall
          '';
        };

      beamshiftTestCheckFor = pkgs:
        let
          deps = beamshiftTestDepsFor pkgs;
          nativeSrc = nativeSrcFor pkgs;
          sherpaLibDir = sherpaOnnxLibDirFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          name = "beamshift-check-test";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          BEAMSHIFT_WEB_DIST = "${dummyWebDistFor pkgs}";
          SHERPA_ONNX_LIB_DIR = "${sherpaLibDir}/lib";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.git
            pkgs.rustc
            pkgs.zstd
          ];
          buildInputs = [ sherpaLibDir ];
          configurePhase = ''
            ${setupCargoEnv pkgs nativeSrc}
            ${unpackTargetCache deps}
          '';
          buildPhase = ''
            runHook preBuild
            export HOME="$TMPDIR/home"
            export XDG_DATA_HOME="$TMPDIR/xdg-data"
            export XDG_STATE_HOME="$TMPDIR/xdg-state"
            export XDG_CONFIG_HOME="$TMPDIR/xdg-config"
            mkdir -p "$HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CONFIG_HOME"
            cargo test --offline --frozen --workspace --exclude beamshift-web
            runHook postBuild
          '';
          installPhase = ''
            mkdir -p "$out"
          '';
        };

      beamshiftClippyWorkspaceCheckFor = pkgs:
        let
          deps = beamshiftCheckWorkspaceDepsFor pkgs;
          nativeSrc = nativeSrcFor pkgs;
          sherpaLibDir = sherpaOnnxLibDirFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          name = "beamshift-check-clippy-workspace";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          BEAMSHIFT_WEB_DIST = "${dummyWebDistFor pkgs}";
          SHERPA_ONNX_LIB_DIR = "${sherpaLibDir}/lib";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.zstd
          ];
          buildInputs = [ sherpaLibDir ];
          configurePhase = ''
            ${setupCargoEnv pkgs nativeSrc}
            ${unpackTargetCache deps}
          '';
          buildPhase = ''
            runHook preBuild
            cargo clippy --offline --frozen --workspace --exclude beamshift-web --all-targets -- -D warnings
            runHook postBuild
          '';
          installPhase = ''
            mkdir -p "$out"
          '';
        };

      visualHarnessVendorFor = pkgs: pkgs.rustPlatform.importCargoLock {
        lockFile = ./tools/visual-harness/Cargo.lock;
      };

      visualHarnessCargoConfigFor = pkgs: (pkgs.formats.toml { }).generate "beamshift-vh-cargo-config.toml" {
        source.crates-io.replace-with = "vendored-sources";
        source.vendored-sources.directory = "${visualHarnessVendorFor pkgs}";
      };

      visualHarnessSrcFor = pkgs:
        let
          fs = pkgs.lib.fileset;
          realSrc = fs.toSource {
            root = ./.;
            fileset = fs.unions [
              ./Cargo.toml
              ./crates/contracts
              ./tools/visual-harness
            ];
          };
          stubMembers = builtins.filter (c: c != "contracts") workspaceCrates;
        in
        pkgs.runCommand "beamshift-visual-harness-src" { } (''
          mkdir -p "$out/crates" "$out/tools"
          cp ${realSrc}/Cargo.toml "$out/Cargo.toml"
          cp -r ${realSrc}/crates/contracts "$out/crates/contracts"
          cp -r ${realSrc}/tools/visual-harness "$out/tools/visual-harness"
        '' + pkgs.lib.concatMapStrings writeStubCrate stubMembers);

      visualHarnessBinFor = pkgs:
        let
          vhSrc = visualHarnessSrcFor pkgs;
          vhCargoConfig = visualHarnessCargoConfigFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          pname = "beamshift-visual-harness-bin";
          version = "0.1.0";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
          ];
          configurePhase = ''
            mkdir -p /build/cargo-home /build/src
            cp "${vhCargoConfig}" /build/cargo-home/config.toml
            cp -r "${vhSrc}/." /build/src/
            chmod -R u+w /build/src
            cd /build/src
          '';
          buildPhase = ''
            runHook preBuild
            cargo build --manifest-path tools/visual-harness/Cargo.toml --offline --frozen --release
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            install -Dm 755 /build/target/release/visual-harness "$out/bin/visual-harness-bin"
            runHook postInstall
          '';
        };

      visualHarnessCheckFor = pkgs:
        let
          vhSrc = visualHarnessSrcFor pkgs;
          vhCargoConfig = visualHarnessCargoConfigFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          name = "beamshift-check-visual-harness";
          dontUnpack = true;
          CARGO_HOME = "/build/cargo-home";
          CARGO_TARGET_DIR = "/build/target";
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
          ];
          configurePhase = ''
            mkdir -p /build/cargo-home /build/src
            cp "${vhCargoConfig}" /build/cargo-home/config.toml
            cp -r "${vhSrc}/." /build/src/
            chmod -R u+w /build/src
            cd /build/src
          '';
          buildPhase = ''
            runHook preBuild
            cargo fmt --manifest-path tools/visual-harness/Cargo.toml --check
            cargo clippy --manifest-path tools/visual-harness/Cargo.toml --offline --frozen --all-targets -- -D warnings
            runHook postBuild
          '';
          installPhase = ''
            mkdir -p "$out"
          '';
        };

      visualHarnessFor = system: pkgs:
        let
          vhBin = visualHarnessBinFor pkgs;
          beamshiftWeb = beamshiftWebFor pkgs;
          beamshiftFonts = beamshiftFontsFor pkgs;
          lockedFontconfig = pkgs.makeFontsConf {
            fontDirectories = [
              pkgs.dejavu_fonts
              pkgs.liberation_ttf
            ];
          };
          lockedPath = pkgs.lib.makeBinPath [
            pkgs.git
            pkgs.gnutar
            pkgs.coreutils
            pkgs.nix
          ];
        in
        pkgs.writeShellApplication {
          name = "visual-harness";
          runtimeInputs = [ pkgs.coreutils ];
          text = ''
            umask 077

            if [ ! -f "$PWD/tools/visual-harness/Cargo.toml" ]; then
              echo "visual-harness must run from repository root containing tools/visual-harness/Cargo.toml (current directory: $PWD)" >&2
              exit 1
            fi

            scratch_base="''${BEAMSHIFT_VH_SCRATCH_BASE:-/tmp}"
            if [ ! -d "$scratch_base" ]; then
              echo "BEAMSHIFT_VH_SCRATCH_BASE directory does not exist: $scratch_base" >&2
              exit 1
            fi

            scratch_dir="$(mktemp -d "''${scratch_base%/}/bvh.XXXXXX")"
            chmod 700 -- "$scratch_dir"

            trap 'if [ -n "''${scratch_dir-}" ] && [ -d "$scratch_dir" ]; then rm -rf -- "$scratch_dir"; fi' EXIT

            scratch_bytes="$(LC_ALL=C printf '%s' "$scratch_dir" | wc -c)"
            if [ "$scratch_bytes" -gt 61 ]; then
              echo "scratch directory path $scratch_dir is $scratch_bytes bytes, exceeding the 61-byte Chromium socket limit; override base directory with BEAMSHIFT_VH_SCRATCH_BASE" >&2
              exit 1
            fi

            private_home="$scratch_dir/h"
            xdg_cache="$scratch_dir/xc"
            xdg_config="$scratch_dir/xg"
            xdg_data="$scratch_dir/xd"
            mkdir -m 700 -- "$private_home" "$xdg_cache" "$xdg_config" "$xdg_data"

            child_pid=""
            trap 'if [ -n "$child_pid" ]; then kill -s INT "$child_pid" 2>/dev/null || true; fi' INT
            trap 'if [ -n "$child_pid" ]; then kill -s TERM "$child_pid" 2>/dev/null || true; fi' TERM

            env -i \
              PATH="${lockedPath}" \
              HOME="$private_home" \
              XDG_CACHE_HOME="$xdg_cache" \
              XDG_CONFIG_HOME="$xdg_config" \
              XDG_DATA_HOME="$xdg_data" \
              TMPDIR="$scratch_dir" \
              FONTCONFIG_FILE="${lockedFontconfig}" \
              BEAMSHIFT_VH_LAUNCHER=1 \
              BEAMSHIFT_VH_CHROMIUM="${pkgs.chromium}/bin/chromium" \
              BEAMSHIFT_VH_FONTCONFIG_FILE="${lockedFontconfig}" \
              BEAMSHIFT_VH_WEB_DIST="${beamshiftWeb}" \
              BEAMSHIFT_VH_FONTS_DIR="${beamshiftFonts}" \
              BEAMSHIFT_VH_SYSTEM="${system}" \
              BEAMSHIFT_VH_SCRATCH_DIR="$scratch_dir" \
              "${vhBin}/bin/visual-harness-bin" "$@" &
            child_pid=$!

            rc=0
            while :; do
              if wait "$child_pid"; then
                rc=0
                break
              else
                rc=$?
                if [ "$rc" -gt 128 ] && kill -0 "$child_pid" 2>/dev/null; then
                  continue
                fi
                break
              fi
            done
            exit "$rc"
          '';
        };
    in
    {
      packages = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          server = beamshiftServerFor system pkgs;
          guest = beamshiftGuestFor pkgs;
        in
        {
          default = server;
          beamshift = server;
          beamshift-server = server;
          beamshift-ctl = pkgs.runCommand "beamshift-ctl"
            {
              meta.mainProgram = "beamshift-ctl";
            } ''
            mkdir -p "$out/bin"
            ln -s "${server}/bin/beamshift-ctl" "$out/bin/beamshift-ctl"
          '';
          beamshift-daemon = pkgs.runCommand "beamshift-daemon"
            {
              meta.mainProgram = "beamshift-daemon";
            } ''
            mkdir -p "$out/bin"
            ln -s "${server}/bin/beamshift-daemon" "$out/bin/beamshift-daemon"
          '';
          beamshift-web = beamshiftWebFor pkgs;
          beamshift-guest = guest;
          beamshift-agentd = pkgs.runCommand "beamshift-agentd"
            {
              meta.mainProgram = "beamshift-agentd";
            } ''
            mkdir -p "$out/bin"
            ln -s "${guest}/bin/beamshift-agentd" "$out/bin/beamshift-agentd"
          '';
        } // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          visual-harness = visualHarnessFor system pkgs;
        } // nixpkgs.lib.optionalAttrs (builtins.hasAttr system agentic-vm.lib.perSystem) (
          let
            harnessGuest = evaluatedHarnessGuestFor system;
          in
          {
            beamshift-harness-manifest = hostHarnessManifestFor system pkgs;
            beamshift-vm = beamshiftVmFor system pkgs;
            harness-agy = harnessPackageFrom harnessGuest "antigravity-cli";
            harness-cc = harnessPackageFrom harnessGuest "claude-code";
            harness-codex = harnessPackageFrom harnessGuest "codex";
            harness-pi = harnessPackageFrom harnessGuest "pi-coding-agent";
          }
        ));
      apps = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          server = self.packages.${system}.default;
        in
        {
          default = {
            type = "app";
            program = "${server}/bin/beamshift";
            meta.description = "Beamshift";
          };
          beamshift-ctl = {
            type = "app";
            program = "${server}/bin/beamshift-ctl";
            meta.description = "Control a running Beamshift server";
          };
        } // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          visual-harness = {
            type = "app";
            program = "${self.packages.${system}.visual-harness}/bin/visual-harness";
            meta.description = "Beamshift visual verification harness";
          };
        });
      checks = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          fmt = beamshiftFmtCheckFor pkgs;
          clippyWeb = beamshiftClippyWebCheckFor pkgs;
          clippyWorkspace = beamshiftClippyWorkspaceCheckFor pkgs;
          test = beamshiftTestCheckFor pkgs;
          noHandDrawnSvgIcons = noHandDrawnSvgIconsCheckFor pkgs;
          cssHygiene = cssHygieneCheckFor pkgs;
          migrationImmutability = migrationImmutabilityCheckFor pkgs;
          rustFileSizes = rustFileSizeCheckFor pkgs;
          visualHarness = visualHarnessCheckFor pkgs;
        in
        {
          inherit fmt test;
          clippy-web = clippyWeb;
          clippy-workspace = clippyWorkspace;
          no-hand-drawn-svg-icons = noHandDrawnSvgIcons;
          css-hygiene = cssHygiene;
          migration-immutability = migrationImmutability;
          rust-file-sizes = rustFileSizes;
          visual-harness = visualHarness;
          default = pkgs.runCommand "beamshift-check" { } ''
            mkdir -p "$out"
            ln -s "${fmt}" "$out/fmt"
            ln -s "${clippyWeb}" "$out/clippy-web"
            ln -s "${clippyWorkspace}" "$out/clippy-workspace"
            ln -s "${test}" "$out/test"
            ln -s "${noHandDrawnSvgIcons}" "$out/no-hand-drawn-svg-icons"
            ln -s "${cssHygiene}" "$out/css-hygiene"
            ln -s "${migrationImmutability}" "$out/migration-immutability"
            ln -s "${rustFileSizes}" "$out/rust-file-sizes"
            ln -s "${visualHarness}" "$out/visual-harness"
          '';
        });
      devShells = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          vmEnv = nixpkgs.lib.optionalAttrs (builtins.hasAttr system agentic-vm.packages) {
            BEAMSHIFT_VM_ATTACH = "${agentic-vm.packages.${system}.isolated-vm-attach}/bin/isolated-vm-attach";
            BEAMSHIFT_VM_MANAGER = "${agentic-vm.packages.${system}.isolated-vm-manager}/bin/isolated-vm-manager";
          } // nixpkgs.lib.optionalAttrs (builtins.hasAttr system agentic-vm.lib.perSystem) {
            BEAMSHIFT_AGENTIC_VM_FLAKE = "${self}";
            BEAMSHIFT_VM_FLAKE_ATTR = "beamshift-vm";
            BEAMSHIFT_HARNESS_MANIFEST = "${hostHarnessManifestFor system pkgs}";
          };
        in
        {
          default = pkgs.mkShell ({
            packages = beamshiftToolsFor pkgs;
            BEAMSHIFT_FONTS_DIR = "${beamshiftFontsFor pkgs}";
            BEAMSHIFT_AGENTIC_VM_FLAKE = "${agentic-vm}";
            SHERPA_ONNX_LIB_DIR = "${sherpaOnnxLibDirFor pkgs}/lib";
            shellHook = ''
              if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
                _repo_root="$(git rev-parse --show-toplevel 2>/dev/null || true)"
                if [ -n "$_repo_root" ] && [ -d "$_repo_root/.githooks" ]; then
                  _hooks_path="${beamshiftGitHooksFor pkgs}"
                  _current_hooks="$(git config --get core.hooksPath 2>/dev/null || true)"
                  case "$_current_hooks" in
                    ""|.githooks|/nix/store/*-beamshift-githooks)
                      if [ "$_current_hooks" != "$_hooks_path" ]; then
                        git config core.hooksPath "$_hooks_path" 2>/dev/null || true
                      fi
                      ;;
                  esac
                fi
              fi
            '';
          } // vmEnv);
        });
    };
}
