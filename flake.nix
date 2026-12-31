{
  description = "Systemd-logind idle inhibitor control with D-Bus interface";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      logind-idle-control =
        {
          lib,
          rustPlatform,
          dbus,
          writeShellScriptBin,
        }:
        let
          sandboxDbusDaemon = writeShellScriptBin "dbus-daemon" ''
            exec ${dbus}/bin/dbus-daemon "''${@/#--session/--config-file=${dbus}/share/dbus-1/session.conf}"
          '';
        in
        rustPlatform.buildRustPackage {
          pname = "logind-idle-control";
          inherit (cargoToml.package) version;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
              ./tests
              ./dist
              ./icons
              ./README.md
              ./LICENSE
            ];
          };

          cargoLock.lockFile = ./Cargo.lock;

          buildFeatures = [ "tray" ];

          nativeCheckInputs = [ sandboxDbusDaemon ];
          checkFlags = [ "--nocapture" ];

          postInstall = ''
            install -Dm644 dist/logind-idle-control.service dist/logind-idle-control-tray.service \
              -t $out/lib/systemd/user
            substituteInPlace $out/lib/systemd/user/logind-idle-control.service \
              --replace-fail /usr/bin/ $out/bin/
            substituteInPlace $out/lib/systemd/user/logind-idle-control-tray.service \
              --replace-fail /usr/bin/ $out/bin/
            install -Dm644 icons/caffeine-cup-full-symbolic.svg icons/caffeine-cup-empty-symbolic.svg \
              -t $out/share/icons/hicolor/scalable/status
            install -Dm644 LICENSE $out/share/licenses/logind-idle-control/LICENSE
            install -Dm644 README.md $out/share/doc/logind-idle-control/README.md
          '';

          meta = {
            inherit (cargoToml.package) description;
            homepage = "https://github.com/MasonRhodesDev/logind-idle-control";
            license = lib.licenses.mit;
            mainProgram = "logind-idle-control";
            platforms = lib.platforms.linux;
          };
        };
    in
    {
      overlays.default = final: _prev: {
        logind-idle-control = final.callPackage logind-idle-control { };
      };

      packages = forAllSystems (pkgs: {
        logind-idle-control = pkgs.callPackage logind-idle-control { };
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.logind-idle-control;
      });

      checks = forAllSystems (pkgs: {
        logind-idle-control = self.packages.${pkgs.stdenv.hostPlatform.system}.logind-idle-control;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.logind-idle-control ];
          packages = [
            pkgs.cargo-deny
            pkgs.clippy
            pkgs.rustfmt
            pkgs.rust-analyzer
          ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
