"""Read-only inventory on the candidate. Never start devices or query accounts."""
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import socket
import subprocess
import sys

home = Path.home()
request = json.loads(sys.argv[1])
ignored = set(json.loads(sys.argv[2]))  # Hardware serials the caller leaves out.
all_facts = not request
wanted = {s.split("=")[0] for s in request}
if "android" in wanted:  # A real device or an emulator.
    wanted.update(("android-device", "android-emulator"))
features, metrics, devices, env, unknown = {}, {}, [], {}, set()
system = platform.system()


def program(path, ext=".exe"):
    return path.with_suffix(ext) if os.name == "nt" else path


def shell_path(value):
    # The inventory schema carries absolute POSIX paths. Keep drive paths
    # in Git Bash form until the final hc launch.
    if os.name == "nt":
        path = Path(value)
        if path.is_absolute() and re.fullmatch(r"[a-zA-Z]:", path.drive):
            return "/" + path.drive[0].lower() + path.as_posix()[2:]
    return value


def want(*names):
    return all_facts or bool(wanted.intersection(names))


def add(name, value="yes"):
    value = str(value)
    if re.fullmatch(r"[a-zA-Z0-9._+-]{1,48}", value):
        features.setdefault(name, set()).add(value)


def command(*args, environment=None, timeout=1.1):
    try:
        # Never pass machine or account details to the coordinator.
        p = subprocess.run(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                           stderr=subprocess.DEVNULL, timeout=timeout, env=environment)
        if p.returncode == 0 and len(p.stdout) <= 4 * 1024 * 1024:
            return p.stdout.decode("utf-8", "replace").strip()
    except (OSError, subprocess.TimeoutExpired):
        pass
    return None


def version(text):
    match = re.search(r"\b(?:v)?(\d+(?:\.\d+){0,3})\b", text or "")
    return match.group(1) if match else None


def device(kind, release, ident, idle, backing=None):
    # Documents only carry opaque keys. Never output identifiers in diagnostics.
    key = hashlib.sha256((kind + ":" + (backing or ident)).encode()).hexdigest()
    if any(d["key"] == key for d in devices):
        return
    devices.append(dict(kind=kind, version=release, id=ident, key=key, idle=idle))
    if idle:
        add(kind, release)


def ios():
    if system != "Darwin":
        return
    paths = [os.getenv("DEVELOPER_DIR"), command("xcode-select", "-p"),
             "/Applications/Xcode.app/Contents/Developer"]
    developer = next((p for p in paths if p and Path(p, "usr/bin/xcodebuild").is_file()), None)
    if not developer:
        return
    xenv = dict(os.environ, DEVELOPER_DIR=developer)
    sdk = command("xcrun", "--sdk", "iphoneos", "--show-sdk-version", environment=xenv)
    build = command("xcodebuild", "-version", environment=xenv, timeout=2.0)
    if not sdk or not version(build) or command("xcodebuild", "-checkFirstLaunchStatus", environment=xenv, timeout=2.0) is None:
        unknown.update(("xcode", "ios-sdk", "ios-simulator"))
        return
    add("ios-sdk", sdk)
    add("xcode", version(build))
    env["DEVELOPER_DIR"] = developer
    if not want("ios-simulator", "ios-runtime"):
        return
    if not command("xcrun", "--sdk", "iphonesimulator", "--show-sdk-version", environment=xenv):
        unknown.add("ios-simulator")
        return
    raw = command("xcrun", "simctl", "list", "--json", environment=xenv, timeout=2.5)
    result = json.loads(raw or "{}")
    for item in result["runtimes"]:
        rid = item["identifier"]
        if item.get("isAvailable") is not True or not rid.startswith("com.apple.CoreSimulator.SimRuntime.iOS-"):
            continue
        release = item["version"]
        add("ios-runtime", release)
        for target in result["devices"].get(rid, []):
            if target.get("isAvailable") is True and target.get("state") in ("Shutdown", "Booted"):
                ident = target["udid"]
                if re.fullmatch("[0-9a-fA-F-]{36}", ident):
                    device("ios-simulator", release, ident.upper(), target["state"] == "Shutdown")


def jdk():
    candidates = [os.getenv("JAVA_HOME")]
    javac = shutil.which("javac")
    if javac and not (system == "Darwin" and javac == "/usr/bin/javac"):
        candidates.append(Path(javac).resolve().parent.parent)
    for pattern in ("/opt/homebrew/opt/openjdk*/libexec/openjdk.jdk/Contents/Home",
                    "/Library/Java/JavaVirtualMachines/*/Contents/Home", "/usr/lib/jvm/*"):
        candidates.extend(sorted(Path("/").glob(pattern[1:])))
    expected = next((x.partition("=")[2] for x in request if x.startswith("jdk=")), "")
    versions = {}
    for folder in filter(None, candidates):
        folder = Path(folder)
        release = folder / "release"
        if not (release.is_file() and os.access(program(folder / "bin/javac"), os.X_OK)
                and os.access(program(folder / "bin/java"), os.X_OK)):
            continue
        found = re.search(r'^JAVA_VERSION="(\d+)', release.read_text()[:16384], re.M)
        if found:
            major = found.group(1)
            versions.setdefault(major, str(folder))
            add("jdk", major)
    if versions:
        preferred = expected or ("17" if "17" in versions else next(iter(versions)))
        if preferred in versions:
            env["JAVA_HOME"] = versions[preferred]


def in_use(lock):
    """Whether an emulator still holds this AVD lock file. Unsure means yes."""
    if os.name == "nt":
        return True
    try:
        if lock.name == "multiinstance.lock":
            # Every run leaves this file behind. A running emulator holds a
            # kernel lock on it, shared with -read-only, that ends with it.
            import fcntl
            with lock.open("rb") as handle:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return False
        # The others name their owner and survive a crash or a reboot.
        pid = int(lock.read_text().strip("\0 \n"))
    except (OSError, ValueError):
        return True
    # That PID may belong to something else by now. Look it up in the full
    # list: on Linux a signal or ps -p can't tell a reused thread ID apart.
    rows = command("ps", "-A", "-o", "pid=,comm=")
    if pid <= 0 or not rows:
        return True
    owner = re.search(rf"(?m)^\s*{pid}\s+(.*)$", rows)
    return bool(owner and re.search("qemu|emulator", owner[1]))


def android():
    roots = [os.getenv("ANDROID_HOME"), os.getenv("ANDROID_SDK_ROOT"), home / "Library/Android/sdk",
             home / "AppData/Local/Android/Sdk", home / "Android/Sdk", home / "Android/sdk", "/opt/homebrew/share/android-commandlinetools",
             "/usr/local/share/android-commandlinetools", "/opt/android-sdk", "/usr/lib/android-sdk"]
    root = next((Path(p) for p in roots if p and (Path(p) / "platforms").is_dir()), None)
    if not root:
        return
    env["ANDROID_HOME"] = str(root)
    builds = [p for p in (root / "build-tools").glob("*") if
              all(os.access(program(p / t, ".bat" if t == "d8" else ".exe"), os.X_OK) for t in ("aapt2", "d8"))]
    if builds and "JAVA_HOME" in env:
        for folder in (root / "platforms").glob("android-*"):
            if re.fullmatch(r"[0-9]+(?:\.[0-9]+)*", folder.name[8:]) and (folder / "android.jar").is_file():
                add("android-sdk", folder.name[8:])
    for image in (root / "system-images").glob("android-*/*/*/system.img"):
        if re.fullmatch(r"[0-9]+(?:\.[0-9]+)*", image.parts[-4][8:]):
            add("android-image", image.parts[-4][8:])
    if not want("android-emulator", "android-accel"):
        return
    emulator = program(root / "emulator/emulator")
    if not os.access(emulator, os.X_OK):
        return
    aenv = dict(os.environ, ANDROID_HOME=str(root), ANDROID_SDK_ROOT=str(root))
    result = command(emulator, "-accel-check", environment=aenv)
    if result is None:
        unknown.add("android-accel")
        unknown.add("android-emulator")
        return
    if not re.search(r"(?m)^\s*0\s*$", result):
        return
    add("android-accel")
    if not os.access(program(root / "platform-tools/adb"), os.X_OK):
        return
    names = command(emulator, "-list-avds", environment=aenv)
    if names is None:
        unknown.add("android-emulator")
        return
    user = Path(os.getenv("ANDROID_EMULATOR_HOME") or os.getenv("ANDROID_USER_HOME") or home / ".android")
    avds = Path(os.getenv("ANDROID_AVD_HOME") or user / "avd")
    for name in sorted(names.splitlines()):
        if not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,89}", name):
            continue
        ini = avds / (name + ".ini")
        if not ini.is_file():
            continue
        settings = dict(line.split("=", 1) for line in ini.read_text().splitlines() if "=" in line)
        path = Path(settings.get("path", avds / (name + ".avd")))
        config = path / "config.ini"
        if not path.is_absolute() or not config.is_file():
            continue
        match = re.search(r"^image\.sysdir\.1\s*=\s*(system-images/android-([0-9.]+)/[\w.-]+/([\w-]+))/?\s*$",
                          config.read_text().replace("\\", "/"), re.M)
        if match and (root / match[1] / "system.img").is_file():
            if match[3] in {"arm64": ["arm64-v8a"], "aarch64": ["arm64-v8a"],
                            "x86_64": ["x86_64", "x86"]}.get(platform.machine().lower().replace("amd64", "x86_64"), []):
                device("android-emulator", match[2], name, not any(map(in_use, path.glob("*.lock"))),
                       str(path.resolve(strict=True)))


def adb(*services):
    """Ask the adb server that runs already. The adb program would start one."""
    with socket.create_connection(("127.0.0.1", int(os.getenv("ANDROID_ADB_SERVER_PORT") or 5037)), 1.0) as s:
        s.settimeout(1.5)
        for service in services:
            s.sendall(b"%04x%s" % (len(service), service.encode()))
            if s.recv(4, socket.MSG_WAITALL) != b"OKAY":
                raise OSError("refused")
        data = b""
        while len(data) < 65536 and (part := s.recv(4096)):
            data += part
        return data.decode("utf-8", "replace")


def phones():
    """Real devices, by cable or wifi. An emulator counts as its AVD."""
    try:
        listed = adb("host:devices-l")[4:].splitlines()
    except ConnectionRefusedError:
        return
    unsure = False
    # The cable first: a phone on both is one device.
    for line in sorted(listed, key=lambda line: " usb:" not in line)[:8]:
        serial, state = (line.split() + ["", ""])[:2]
        if serial.startswith("emulator-") or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,89}", serial):
            continue
        # Known by name: send an ignored phone no command at all.
        if not ignored.isdisjoint((serial, re.sub(r"^adb-(.+)-\w+\._adb-tls-connect\._tcp$", r"\1", serial))):
            continue
        if state != "device":
            unsure = True
            continue
        try:
            text = adb("host:transport:" + serial, "shell:getprop ro.build.version.sdk; getprop ro.serialno; "
                       "echo qemu=$(getprop ro.kernel.qemu)$(getprop ro.boot.qemu)")
        except OSError:
            unsure = True
            continue
        level, hardware, qemu = (text.split() + ["", "", ""])[:3]
        if hardware in ignored:
            continue
        if qemu == "qemu=" and re.fullmatch("[0-9]{1,3}", level):
            device("android-device", level, serial, True, hardware)
    if unsure and "android-device" not in features:
        unknown.add("android-device")


def graphics():
    if shutil.which("nvidia-smi"):
        sizes = command("nvidia-smi", "--query-gpu=memory.free", "--format=csv,noheader,nounits")
        if sizes and all(n.strip().isdigit() for n in sizes.splitlines()):
            add("gpu", "nvidia")
            metrics["vram-mib"] = max(int(n) for n in sizes.splitlines())
            if shutil.which("nvcc"):
                add("cuda")
        else:
            unknown.update(("gpu", "vram-mib", "cuda"))


def probe():
    tools = {"git", "python3", "node", "npm", "pnpm", "bun", "go", "cargo", "rustc", "dotnet",
             "make", "cmake", "gradle", "adb", "docker", "flutter", "swift", "playwright"}
    tools.update(q[5:] for q in request if q.startswith("tool="))
    tools.update(("java", "javac", "emulator"))
    metrics["disk-gib"] = shutil.disk_usage(home).free // (1024 ** 3)
    for names, check in [
        (("jdk", "android-sdk"), jdk),
        (("android-sdk", "android-image", "android-accel", "android-emulator"), android),
        (("android-device",), phones),
        (("ios-sdk", "ios-simulator", "ios-runtime", "xcode"), ios),
        (("gpu", "cuda", "vram-mib"), graphics),
    ]:
        if want(*names):
            try:
                check()
            except (OSError, ValueError, KeyError, TypeError, AttributeError):
                unknown.update(names)
    # Keep this search order in sync with Binding::paths on the caller.
    search = []
    if "JAVA_HOME" in env:
        search.append(env["JAVA_HOME"] + "/bin")
    if "ANDROID_HOME" in env:
        search.extend(env["ANDROID_HOME"] + "/" + sub for sub in ("platform-tools", "emulator"))
    search.append(os.environ.get("PATH", os.defpath))
    for tool in sorted(tools):
        if (found := shutil.which(tool, path=os.pathsep.join(search))) and not (os.name == "nt" and "\\windowsapps\\" in found.lower()):
            add("tool", tool)
    print(json.dumps(dict(features={k: sorted(v) for k, v in features.items()}, metrics=metrics,
                          devices=devices[:128], env={k: shell_path(v) for k, v in env.items()}, unknown=sorted(unknown)), separators=(",", ":")))


if __name__ == "__main__":
    probe()
