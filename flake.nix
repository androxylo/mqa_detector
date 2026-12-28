{
  description = "Read-only FLAC library auditor with bundled SQLite and read-only MCP stdio server";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" "x86_64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f (import nixpkgs { inherit system; }));
    in
    {
      packages = forAllSystems (pkgs:
        let
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "mqa-detector";
            version = cargoToml.workspace.package.version;
            src = self;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.sqlite ];
            buildNoDefaultFeatures = true;
            buildFeatures = [ "system-sqlite" ];
            cargoBuildFlags = [ "-p" "mqa-detector" "--bin" "mqa-detector" ];
            doCheck = false;
            meta = with pkgs.lib; {
              description = "Read-only FLAC library auditor (fake hi-res, lossy origin, MQA, bitstreams, DR, defects) + MCP server";
              homepage = "https://github.com/androxylo/mqa_detector";
              license = licenses.gpl3Plus;
              mainProgram = "mqa-detector";
            };
          };
        });
      checks = forAllSystems (pkgs: { default = self.packages.${pkgs.system}.default; });
      overlays.default = final: prev: { mqa-detector = self.packages.${prev.system}.default; };
    };
}
