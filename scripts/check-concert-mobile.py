#!/usr/bin/env python3
"""Run the installed Apple and Android Sapflow consumers in disposable ARM64 runtimes."""

import argparse
from contextlib import suppress
import json
import os
from pathlib import Path
import platform
import secrets
import shutil
import signal
import socket
import subprocess
import tempfile
from zipfile import ZipFile


ROOT = Path(__file__).resolve().parents[1]


def run(*args, env=None, timeout=90, stdin="", check=True):
    result = subprocess.run(args, env=env, input=stdin, text=True, capture_output=True, timeout=timeout)
    if check and result.returncode:
        raise RuntimeError(f"{Path(args[0]).name} failed ({result.returncode})\n"
                           f"{result.stdout[-800:]}\n{result.stderr[-1800:]}")
    return result.stdout.strip()


def check_consumer(output, language, ownership):
    # A JVM or simulator launcher can exit successfully without running main.
    for phrase in ("shared AAC timing views", "programme window checkpoints", ownership):
        line = f"Sapflow {language} {phrase} passed"
        if line not in output.splitlines():
            raise RuntimeError(f"Missing consumer result {line}\n{output[-500:]}")
        print(line, flush=True)


def ios(packages, work):
    apple = packages / "apple"
    lib = apple / "SapflowFFI.xcframework/ios-arm64-simulator"
    sdk = run("xcrun", "--sdk", "iphonesimulator", "--show-sdk-path")
    target = "arm64-apple-ios15.0-simulator"
    swiftc = ["xcrun", "--sdk", "iphonesimulator", "swiftc", "-target", target, "-sdk", sdk,
              "-module-cache-path", work / "cache", "-I", lib / "Headers", "-I", work]
    # Compile as a separate module so the consumer sees only the public facade.
    obj = work / "Sapflow.o"
    run(*swiftc, "-parse-as-library", "-module-name", "Sapflow", "-emit-module",
        "-emit-module-path", work / "Sapflow.swiftmodule", "-emit-object",
        apple / "Sources/Sapflow/Sapflow.swift", "-o", obj)
    main = work / "main.swift"
    main.write_text("import Sapflow\n" + (ROOT / "tests/native/consumer.swift").read_text())
    consumer = work / "consumer"
    run(*swiftc, main, obj, lib / "libsapflow_ffi.a", "-o", consumer)
    available = json.loads(run("xcrun", "simctl", "list", "runtimes", "--json"))["runtimes"]
    runtimes = [runtime for runtime in available if runtime["isAvailable"]
                and runtime["identifier"].startswith("com.apple.CoreSimulator.SimRuntime.iOS-")]
    runtime = max(runtimes, key=lambda row: tuple(map(int, row["version"].split("."))))
    print(f'iOS {runtime["version"]} simulator, ARM64', flush=True)
    devices = work / "devices"
    devices.mkdir()
    simctl = ["xcrun", "simctl", "--set", devices]
    identifier = run(*simctl, "create", "Sapflow consumer",
                     "com.apple.CoreSimulator.SimDeviceType.iPhone-16", runtime["identifier"])
    try:
        run(*simctl, "bootstatus", identifier, "-b", timeout=150)
        output = run(*simctl, "spawn", identifier, consumer, timeout=35)
        check_consumer(output, "Swift", "ownership consumer")
    finally:
        with suppress(subprocess.TimeoutExpired):
            run(*simctl, "shutdown", identifier, check=False, timeout=30)
        run(*simctl, "delete", identifier)


def emulator_port():
    # The emulator reserves two adjacent TCP ports. Check both and also verify
    # the launched AVD's name before using or shutting down any adb transport.
    for port in range(5584, 5553, -2):
        try:
            with socket.socket() as console, socket.socket() as bridge:
                console.bind(("127.0.0.1", port))
                bridge.bind(("127.0.0.1", port + 1))
                return port
        except OSError:
            continue
    raise RuntimeError("No free emulator port pair")


def android(packages, work):
    sdk = Path(os.environ.get("ANDROID_HOME", Path.home() / "Library/Android/sdk"))
    java = os.environ.get("JAVA_HOME", "/opt/homebrew/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home")
    name = "sapflow-" + secrets.token_hex(6)
    home = work / ".android"
    avds = home / "avd"
    avds.mkdir(parents=True)
    with socket.socket() as bridge:
        bridge.bind(("127.0.0.1", 0))
        server_port = str(bridge.getsockname()[1])
    env = {"PATH": f"{java}/bin:{os.environ['PATH']}", "HOME": str(work), "TMPDIR": str(work),
           "ANDROID_HOME": str(sdk), "ANDROID_USER_HOME": str(home), "ANDROID_AVD_HOME": str(avds),
           "JAVA_HOME": java, "JAVA_TOOL_OPTIONS": f"-Duser.home={work} -Djava.io.tmpdir={work}",
           "ANDROID_ADB_SERVER_PORT": server_port, "ADB_MDNS_AUTO_CONNECT": "0"}
    archives = list((packages / "android-arm64-v8a-x86_64").glob("sapflow-*.aar"))
    if len(archives) != 1:
        raise RuntimeError("Expected one packaged ARM64/x86_64 AAR")
    libs = ["libsapflow_ffi.so", "libsapflow_jni.so"]
    with ZipFile(archives[0]) as archive:
        for entry in ["classes.jar", *["jni/arm64-v8a/" + lib for lib in libs]]:
            (work / Path(entry).name).write_bytes(archive.read(entry))
    classes = work / "classes.jar"
    consumer = work / "consumer.jar"
    dex = work / "consumer.zip"
    run("kotlinc", "-language-version", "2.2", "-api-version", "2.2", ROOT / "tests/native/Consumer.kt",
        "-cp", classes, "-include-runtime", "-jvm-target", "1.8", "-d", consumer, env=env)
    run(sdk / "build-tools/35.0.0/d8", "--min-api", "35", "--lib", sdk / "platforms/android-35/android.jar",
        "--output", dex, classes, consumer, env=env)
    manager = sdk / "cmdline-tools/latest/bin/avdmanager"
    run(manager, "create", "avd", "--name", name,
        "--package", "system-images;android-35;default;arm64-v8a", "--device", "pixel_5", stdin="no\n", env=env)
    try:
        run_android_consumer(sdk, env, name, work, dex, libs, server_port)
    finally:
        run(manager, "delete", "avd", "-n", name, env=env)
        if (avds / f"{name}.ini").exists() or (avds / f"{name}.avd").exists():
            raise RuntimeError("Disposable Android AVD still present after deletion")


def run_android_consumer(sdk, env, name, work, dex, libs, server_port):
    port = emulator_port()
    server = [sdk / "platform-tools/adb", "-P", server_port]
    adb = [*server, "-s", f"emulator-{port}"]
    # A private server with a non-existent USB serial does not attach to phones.
    run(*server, "--one-device", name, "start-server", env=env, timeout=15)
    emulator = None
    owned = False
    try:
        command = [sdk / "emulator/emulator", "-avd", name, "-port", str(port), "-no-window",
                   "-no-audio", "-no-boot-anim", "-no-snapshot", "-no-metrics", "-no-sim",
                   "-camera-back", "none", "-camera-front", "none", "-dns-server", "127.0.0.1",
                   "-gpu", "swiftshader", "-cores", "2", "-memory", "2048", "-partition-size", "1536"]
        emulator = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                    stderr=subprocess.DEVNULL)
        print("Booting Android API 35 emulator, ARM64", flush=True)
        run(*adb, "wait-for-device", env=env, timeout=90)
        owned = emulator.poll() is None and name in run(*adb, "emu", "avd", "name", env=env).splitlines()
        if not owned:
            raise RuntimeError("Emulator identity mismatch")
        run(*adb, "shell", 'until [ "$(getprop sys.boot_completed)" = 1 ]; do sleep 1; done', env=env, timeout=120)
        if (run(*adb, "shell", "getprop ro.product.cpu.abi", env=env) != "arm64-v8a"
                or run(*adb, "shell", "getprop ro.build.version.sdk", env=env) != "35"):
            raise RuntimeError("Unexpected Android ABI or API level")
        remote = "/data/local/tmp/" + name
        run(*adb, "shell", "mkdir", remote, env=env)
        run(*adb, "push", dex, *(work / lib for lib in libs), remote + "/", env=env)
        output = run(*adb, "shell", f"cd {remote} && chmod 444 consumer.zip && "
                     f"CLASSPATH={remote}/consumer.zip LD_LIBRARY_PATH={remote} "
                     f"app_process64 -Djava.library.path={remote} /system/bin ConsumerKt", env=env, timeout=35)
        check_consumer(output, "Kotlin", "direct-buffer ownership consumer")
    finally:
        try:
            if emulator and emulator.poll() is None:
                if owned:
                    with suppress(subprocess.TimeoutExpired):
                        run(*adb, "emu", "kill", env=env, check=False, timeout=10)
                else:
                    emulator.terminate()
                try:
                    emulator.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    emulator.kill()
                    emulator.wait(timeout=10)
        finally:
            run(*server, "kill-server", env=env, timeout=10)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--packages", type=Path, default=ROOT / "target/native-packages")
    parser.add_argument("--only", choices=("ios", "android"))
    args = parser.parse_args()
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        parser.error("Use an Apple Silicon Mac with the iOS simulator and Android ARM64 system image")
    if shutil.disk_usage(tempfile.gettempdir()).free < 5 * 1024**3:
        parser.error("Keep at least 5 GiB free for the disposable devices")
    for name, check in (("ios", ios), ("android", android)):
        if not args.only or args.only == name:
            with tempfile.TemporaryDirectory(prefix="sapflow-mobile-") as scratch:
                check(args.packages.resolve(), Path(scratch))


if __name__ == "__main__":
    def stop(_signal, _frame):
        raise KeyboardInterrupt
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGHUP, stop)
    main()
