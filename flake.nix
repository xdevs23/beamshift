{
  description = "Beamshift";
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    agentic-vm.url = "github:xdevs23/agentic-vm";
    claude-code-10x = {
      url = "gitlab:xdevs23/claude-code-10x";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.agentic-vm.follows = "agentic-vm";
    };
  };
  outputs = { self, nixpkgs, agentic-vm, claude-code-10x, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      workspaceSrcFor = pkgs:
        let
          fs = pkgs.lib.fileset;
        in
        fs.toSource {
          root = ./.;
          fileset = fs.difference
            (fs.unions [ ./Cargo.toml ./Cargo.lock ./LICENSE ./crates ])
            (fs.maybeMissing ./crates/web/dist);
        };
      beamshiftToolsFor = pkgs: [
        pkgs.rustc
        pkgs.cargo
        pkgs.clippy
        pkgs.rustfmt
        pkgs.gcc
        pkgs.lld
        pkgs.wasm-bindgen-cli
        pkgs.tailwindcss_4
      ];
      beamshiftFontsFor = pkgs: pkgs.runCommand "beamshift-fonts" { } ''
        mkdir -p "$out"
        ln -s "${pkgs.mona-sans}/share/fonts/truetype/MonaSansVF[wdth,opsz,wght].ttf" "$out/MonaSans.ttf"
        ln -s "${pkgs.nerd-fonts.iosevka-term}/share/fonts/truetype/NerdFonts/IosevkaTerm/IosevkaTermNerdFontMono-Regular.ttf" "$out/"
        ln -s "${pkgs.nerd-fonts.iosevka-term}/share/fonts/truetype/NerdFonts/IosevkaTerm/IosevkaTermNerdFontMono-Medium.ttf" "$out/"
        ln -s "${pkgs.nerd-fonts.iosevka-term}/share/fonts/truetype/NerdFonts/IosevkaTerm/IosevkaTermNerdFontMono-SemiBold.ttf" "$out/"
        ln -s "${pkgs.nerd-fonts.iosevka-term}/share/fonts/truetype/NerdFonts/IosevkaTerm/IosevkaTermNerdFontMono-Bold.ttf" "$out/"
      '';
      beamshiftClipboardShimFor = pkgs: pkgs.runCommandCC "beamshift-clipboard-shim" {
        nativeBuildInputs = [ pkgs.rustc ];
      } ''
        mkdir -p "$out/bin" build
        rustc --edition 2024 -O --crate-type lib --crate-name beamshift_clipboard_shim \
          ${./crates/clipboard-shim/src/lib.rs} --out-dir build
        rustc --edition 2024 -O --crate-name wl_paste \
          ${./crates/clipboard-shim/src/bin/wl_paste.rs} \
          --extern beamshift_clipboard_shim=build/libbeamshift_clipboard_shim.rlib \
          -o "$out/bin/wl-paste"
        rustc --edition 2024 -O --crate-name wl_copy \
          ${./crates/clipboard-shim/src/bin/wl_copy.rs} \
          --extern beamshift_clipboard_shim=build/libbeamshift_clipboard_shim.rlib \
          -o "$out/bin/wl-copy"
        rustc --edition 2024 -O --crate-name beamshift_vm_filesd \
          ${./crates/clipboard-shim/src/bin/beamshift_vm_filesd.rs} \
          --extern beamshift_clipboard_shim=build/libbeamshift_clipboard_shim.rlib \
          -o "$out/bin/beamshift-vm-filesd"
      '';
      beamshiftWebFor = pkgs: pkgs.stdenv.mkDerivation {
        pname = "beamshift-web";
        version = "0.1.0";
        src = workspaceSrcFor pkgs;
        cargoDeps = pkgs.rustPlatform.importCargoLock {
          lockFile = ./Cargo.lock;
        };
        nativeBuildInputs = [
          pkgs.cargo
          pkgs.rustc
          pkgs.lld
          pkgs.wasm-bindgen-cli
          pkgs.tailwindcss_4
          pkgs.rustPlatform.cargoSetupHook
        ];
        buildPhase = ''
          runHook preBuild
          cargo build --offline --frozen --release --target wasm32-unknown-unknown -p beamshift-web
          runHook postBuild
        '';
        installPhase = ''
          runHook preInstall
          mkdir -p "$out"
          cp crates/web/index.html "$out/"
          tailwindcss --cwd crates/web -i style.css -o "$out/style.css" --minify
          wasm-bindgen --target web --no-typescript \
            --out-dir "$out" \
            target/wasm32-unknown-unknown/release/beamshift_web.wasm
          runHook postInstall
        '';
      };
      beamshiftServerFor = system: pkgs:
        let
          beamshiftWeb = beamshiftWebFor pkgs;
          beamshiftFonts = beamshiftFontsFor pkgs;
          hasVmLib = builtins.hasAttr system agentic-vm.lib.perSystem;
          hasVmPkgs = builtins.hasAttr system agentic-vm.packages;
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = "beamshift-server";
          version = "0.1.0";
          src = workspaceSrcFor pkgs;
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "-p" "beamshift-server" ];
          doCheck = false;
          BEAMSHIFT_WEB_DIST = "${beamshiftWeb}";
          nativeBuildInputs = [ pkgs.makeWrapper ];
          postInstall = ''
            wrapProgram "$out/bin/beamshift-server" \
              --set-default BEAMSHIFT_FONTS_DIR "${beamshiftFonts}" \
              ${if hasVmLib then ''
              --set-default BEAMSHIFT_AGENTIC_VM_FLAKE "${self}" \
              --set-default BEAMSHIFT_VM_FLAKE_ATTR "beamshift-vm" \
              '' else ''
              --set-default BEAMSHIFT_AGENTIC_VM_FLAKE "${agentic-vm}" \
              ''} \
              ${pkgs.lib.optionalString hasVmPkgs ''
              --set-default BEAMSHIFT_VM_ATTACH "${agentic-vm.packages.${system}.isolated-vm-attach}/bin/isolated-vm-attach" \
              --set-default BEAMSHIFT_VM_MANAGER "${agentic-vm.packages.${system}.isolated-vm-manager}/bin/isolated-vm-manager" \
              ''}
          '';
          meta.mainProgram = "beamshift-server";
        };
      beamshiftVmFor = system: pkgs:
        let
          shim = beamshiftClipboardShimFor pkgs;
          vmLib = agentic-vm.lib.perSystem.${system};
          cc10xBase = (claude-code-10x.packages.${system} or { }).claude-base or null;
          clipboardLaunchExt = pkgs.writeShellApplication {
            name = "beamshift-clipboard-launch";
            runtimeInputs = [ pkgs.coreutils ];
            text = ''
              DATA_DIR="$3"
              if [ -n "''${BEAMSHIFT_CLIPBOARD_HOST_FILE-}" ] && [ -r "$BEAMSHIFT_CLIPBOARD_HOST_FILE" ]; then
                cp "$BEAMSHIFT_CLIPBOARD_HOST_FILE" "$DATA_DIR/beamshift-clipboard.json"
                chmod 600 "$DATA_DIR/beamshift-clipboard.json"
              fi
            '';
          };
          clipboardGuestModule = { ... }: {
            environment.systemPackages = [ shim ];
            environment.variables = {
              WAYLAND_DISPLAY = "beamshift";
            };
            systemd.services.beamshift-vm-filesd = {
              description = "Beamshift VM file streaming daemon";
              wantedBy = [ "multi-user.target" ];
              after = [ "isolated-vm-setup.service" "network.target" ];
              unitConfig.ConditionPathExists = "/run/isolated-vm-host/beamshift-clipboard.json";
              serviceConfig = {
                ExecStart = "${shim}/bin/beamshift-vm-filesd";
                Restart = "always";
                RestartSec = "2s";
              };
            };
          };
          cc10xGuestModule = { config, lib, pkgs, ... }:
            let
              cc10xPkg = import "${claude-code-10x}/nix/wrap-claude.nix" {
                inherit pkgs;
                base = cc10xBase;
                tools = [ ];
              };
              vmHostPlugin = pkgs.runCommand "beamshift-10x-vm-host-plugin" { } ''
                cp -r ${agentic-vm}/harnesses/cc/vm-host $out
                chmod -R u+w $out
                cp -r ${config.isolatedVm.reportLibrary} $out/hooks/report
              '';
              entrypoint = pkgs.writeShellApplication {
                name = "beamshift-10x-entrypoint";
                runtimeInputs = [ pkgs.coreutils ];
                text = builtins.readFile "${agentic-vm}/harnesses/cc/entrypoint.sh";
              };
              start = pkgs.writeShellScript "beamshift-10x" ''
                export CLAUDE_CODE_PLUGIN_DIRS="${vmHostPlugin}''${CLAUDE_CODE_PLUGIN_DIRS:+:$CLAUDE_CODE_PLUGIN_DIRS}"
                exec ${lib.getExe entrypoint} ${lib.getExe cc10xPkg} ${config.agenticVm.promptFile} \
                  --dangerously-skip-permissions "$@"
              '';
              runningExecutable = pkgs.runCommand "beamshift-10x-executable" { } ''
                bin=${cc10xPkg}/bin
                if [ -e "$bin/.claude-wrapped" ]; then
                  ln -s "$bin/.claude-wrapped" $out
                else
                  ln -s "$bin/claude" $out
                fi
              '';
              binAlias = pkgs.runCommand "claude-10x-bin" { } ''
                mkdir -p "$out/bin"
                ln -s "${lib.getExe cc10xPkg}" "$out/bin/claude-10x"
              '';
            in
            {
              agenticVm.harnesses."10x" = {
                name = "10x";
                command = start;
                program = "${runningExecutable}";
              };
              environment.systemPackages = [ binAlias ];
            };
        in
        (vmLib.agentVm {
          name = "beamshift-agentic-vm";
          harnesses = builtins.attrNames vmLib.harnesses;
          guestModules = [ clipboardGuestModule ]
            ++ pkgs.lib.optional (cc10xBase != null) cc10xGuestModule;
          launchExtensions = [ clipboardLaunchExt ];
        }).launcher;
      beamshiftCheckFor = pkgs:
        let
          beamshiftWeb = beamshiftWebFor pkgs;
        in
        pkgs.stdenv.mkDerivation {
          name = "beamshift-check";
          src = workspaceSrcFor pkgs;
          cargoDeps = pkgs.rustPlatform.importCargoLock {
            lockFile = ./Cargo.lock;
          };
          BEAMSHIFT_WEB_DIST = "${beamshiftWeb}";
          nativeBuildInputs = beamshiftToolsFor pkgs ++ [ pkgs.rustPlatform.cargoSetupHook ];
          buildPhase = ''
            runHook preBuild
            cargo fmt --all --check
            cargo clippy --offline --frozen --target wasm32-unknown-unknown -p beamshift-web -p beamshift-contracts -- -D warnings
            cargo clippy --offline --frozen --workspace --exclude beamshift-web --all-targets -- -D warnings
            runHook postBuild
          '';
          installPhase = ''
            mkdir -p "$out"
          '';
        };
    in
    {
      packages = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          server = beamshiftServerFor system pkgs;
        in
        {
          default = server;
          beamshift-server = server;
          beamshift-authorize = pkgs.runCommand "beamshift-authorize"
            {
              meta.mainProgram = "beamshift-authorize";
            } ''
            mkdir -p "$out/bin"
            ln -s "${server}/bin/beamshift-authorize" "$out/bin/beamshift-authorize"
          '';
          beamshift-web = beamshiftWebFor pkgs;
          beamshift-clipboard-shim = beamshiftClipboardShimFor pkgs;
        } // nixpkgs.lib.optionalAttrs (builtins.hasAttr system agentic-vm.lib.perSystem) {
          beamshift-vm = beamshiftVmFor system pkgs;
        });
      apps = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          server = self.packages.${system}.default;
        in
        {
          default = {
            type = "app";
            program = "${server}/bin/beamshift-server";
            meta.description = "Beamshift";
          };
          beamshift-authorize = {
            type = "app";
            program = "${server}/bin/beamshift-authorize";
            meta.description = "Generate a one-time Beamshift browser access link";
          };
        });
      checks = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = beamshiftCheckFor pkgs;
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
          };
        in
        {
          default = pkgs.mkShell ({
            packages = beamshiftToolsFor pkgs;
            BEAMSHIFT_FONTS_DIR = "${beamshiftFontsFor pkgs}";
            BEAMSHIFT_AGENTIC_VM_FLAKE = "${agentic-vm}";
          } // vmEnv);
        });
    };
}
