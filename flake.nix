{
  description = "scx_llm - LLM-based sched_ext CPU scheduler";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    scx = {
      url = "github:sched-ext/scx";
      flake = false;
    };
  };

  outputs = { self, nixpkgs, scx }: let
    system = "x86_64-linux";
    pkgs = import nixpkgs { inherit system; };

    # scx crates from the pinned source
    scxSrc = scx;
  in {
    packages.${system}.default = pkgs.rustPlatform.buildRustPackage {
      pname = "scx_llm";
      version = "0.1.0";
      src = ./.;

      cargoLock.lockFile = ./Cargo.lock;

      nativeBuildInputs = with pkgs; [
        llvmPackages.clang
        llvmPackages.llvm
        rustPlatform.bindgenHook
        pkg-config
      ];

      buildInputs = with pkgs; [
        elfutils
        zlib
        zstd
        openssl
      ];

      hardeningDisable = [ "zerocallusedregs" ];

      env = {
        BPF_CLANG = "${pkgs.llvmPackages.clang}/bin/clang";
        RUSTFLAGS = "-C relocation-model=pic -C link-args=-lelf -C link-args=-lz -C link-args=-lzstd";
      };
    };

    devShells.${system}.default = pkgs.mkShell {
      nativeBuildInputs = with pkgs; [
        cargo
        rustc
        rust-analyzer
        clippy
        rustfmt
        llvmPackages.clang
        llvmPackages.llvm
        rustPlatform.bindgenHook
        pkg-config
      ];

      buildInputs = with pkgs; [
        elfutils
        zlib
        zstd
        openssl
      ];

      hardeningDisable = [ "zerocallusedregs" ];

      env = {
        BPF_CLANG = "${pkgs.llvmPackages.clang}/bin/clang";
        RUSTFLAGS = "-C relocation-model=pic -C link-args=-lelf -C link-args=-lz -C link-args=-lzstd";
      };
    };

    # Requires: nix build --option sandbox false .#checks.x86_64-linux.integration
    # The VM needs real network access to reach the Ollama instance.
    checks.${system}.integration = pkgs.testers.runNixOSTest {
      name = "scx-llm-integration";

      nodes.machine = { config, pkgs, lib, ... }: {
        virtualisation = {
          cores = 4;
          memorySize = 2048;
          # Replace default VDE networking with SLIRP (user-mode) so the
          # VM can reach the host network and the real Ollama instance.
          vlans = lib.mkForce [];
          qemu.networkingOptions = [
            "-nic user,model=virtio-net-pci"
          ];
        };

        # Static IP config for QEMU SLIRP network
        networking = {
          useDHCP = false;
          interfaces.eth0 = {
            useDHCP = false;
            ipv4.addresses = [{ address = "10.0.2.15"; prefixLength = 24; }];
          };
          defaultGateway = "10.0.2.2";
          nameservers = [ "10.0.2.3" ];
        };

        environment.systemPackages = [
          self.packages.${system}.default
          pkgs.procps
          pkgs.coreutils
          pkgs.curl
        ];

        boot.kernelPatches = [];
      };

      testScript = ''
        machine.wait_for_unit("multi-user.target")
        machine.wait_for_unit("network.target")

        # Verify network connectivity to Ollama
        machine.succeed("curl -sf --max-time 5 http://192.168.50.153:11434/api/tags >/dev/null")

        # Verify sched_ext is available and disabled
        machine.succeed("test -f /sys/kernel/sched_ext/state")
        state = machine.succeed("cat /sys/kernel/sched_ext/state").strip()
        assert state == "disabled", f"Expected disabled, got {state}"

        # Start the scheduler daemon with the real Ollama instance.
        # 30s timeout per LLM call (single 3090 can be slow).
        machine.succeed(
            "scx_llm --llm-url http://192.168.50.153:11434 --timeout-ms 30000 -v &>/tmp/scx_llm.log &"
        )
        machine.sleep(3)

        # Verify scheduler is loaded
        state = machine.succeed("cat /sys/kernel/sched_ext/state").strip()
        assert state == "enabled", f"Expected enabled, got {state}"

        # Run a sustained workload to generate scheduling events across
        # multiple LLM round-trips (each takes several seconds on a 3090)
        machine.succeed("dd if=/dev/urandom of=/dev/null bs=4K &")
        machine.succeed("dd if=/dev/urandom of=/dev/null bs=4K &")
        machine.succeed("dd if=/dev/urandom of=/dev/null bs=4K &")
        machine.succeed("dd if=/dev/urandom of=/dev/null bs=4K &")

        # Wait long enough for several LLM round-trips on a single 3090
        machine.sleep(120)

        # Verify system is still alive
        machine.succeed("true")

        # Check that the LLM actually dispatched tasks
        logs = machine.succeed("cat /tmp/scx_llm.log")
        assert "LLM dispatched" in logs, \
            f"Expected 'LLM dispatched' in logs but not found. Logs:\n{logs[-2000:]}"

        # Stop the scheduler. SIGTERM first; if blocked on an LLM call,
        # fall back to SIGKILL after a few seconds.
        machine.succeed("pkill scx_llm || true")
        machine.sleep(5)
        machine.succeed("pkill -9 scx_llm || true")
        machine.sleep(3)

        # Verify sched_ext is disabled again (kernel auto-detaches on process exit)
        state = machine.succeed("cat /sys/kernel/sched_ext/state").strip()
        assert state == "disabled", f"Expected disabled after stop, got {state}"

        # Print logs for inspection
        print(machine.succeed("cat /tmp/scx_llm.log"))
      '';
    };
  };
}
