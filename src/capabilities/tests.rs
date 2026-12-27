use super::*;

fn requirements(raw: &str) -> Requirements {
    Requirements::parse(raw.split(',')).unwrap()
}

#[test]
fn rejects_partial_invalid_and_arbitrary_requests() {
    for s in [
        "",
        "ios-simulator=../x",
        "ios-sdk=1.2.",
        "cpu=1",
        "tool=./run",
        "tool=foo bar",
        "cores=0",
        "tool=$(touch)",
        "os=darwin",
        "jdk=17,jdk=21",
        "tool=git,",
        "mode=idle",
    ] {
        assert!(Requirements::parse(s.split(',')).is_err(), "{s}");
    }
    assert!(requirements("ios-simulator=27.3,tool=cargo,tool=rustc").device());
}

#[test]
fn filters_by_version_resource_floor_and_observation_errors() {
    let mut inv = Inventory::default();
    inv.features
        .insert("android-sdk".into(), ["35".into(), "36".into()].into());
    inv.metrics.insert("cores".into(), 6);
    inv.metrics.insert("free-ram-mib".into(), 2048);
    assert!(inv
        .check(&requirements("android-sdk=35,cores=6,free-ram-mib=1024"))
        .is_ok());
    for req in [
        "android-sdk=34",
        "cores=7",
        "free-ram-mib=2049",
        "vram-mib=1",
        "ios-simulator",
        "tool=python3",
    ] {
        assert!(inv.check(&requirements(req)).is_err(), "{req}");
    }
    inv.unknown.insert("android-sdk".into());
    assert!(inv.check(&requirements("android-sdk=35")).is_err());
}

#[test]
fn inventory_excludes_private_data_and_rejects_environment_injection() {
    let mut inv = Inventory::default();
    inv.devices.push(Device {
        idle: true,
        kind: "android-emulator".into(),
        version: "35".into(),
        id: "PRIVATE_ID".into(),
        key: "a".repeat(64),
    });
    inv.env
        .insert("JAVA_HOME".into(), "/opt/PRIVATE_SDK".into());
    assert!(inv.validate());
    assert!(!inv.public(None).to_string().contains("PRIVATE"));
    inv.env.insert("BASH_ENV".into(), "/tmp/run".into());
    assert!(!inv.validate());
    inv.env.clear();
    inv.features
        .insert("secret".into(), ["value".into()].into());
    assert!(!inv.validate());
}

#[test]
fn probe_detects_only_quiescent_devices_and_never_boots_them() {
    let fixture = r#"
from tempfile import TemporaryDirectory
with TemporaryDirectory() as tmp:
    home = Path(tmp)
    root = home / "sdk"
    os.environ["ANDROID_HOME"] = str(root)
    os.environ["ANDROID_AVD_HOME"] = str(home / "vd")
    os.environ["DEVELOPER_DIR"] = str(home / "dev")
    def put(path, data=""):
        path.parent.mkdir(parents=True,exist_ok=True)
        path.write_text(data)
        path.chmod(0o700)
    for p in ["platforms/android-35/android.jar","build-tools/35/d8","build-tools/35/aapt2","platform-tools/adb",
              "emulator/emulator","system-images/android-35/google_apis/arm64-v8a/system.img"]:
        f = root/p
        put(f if f.suffix else program(f, ".bat" if f.name=="d8" else ".exe"))
    put(home/"dev/usr/bin/xcodebuild")
    put(program(home/"jdk/bin/java"))
    put(program(home/"jdk/bin/javac"))
    put(home/"jdk/release",'JAVA_VERSION="17.0.2"')
    os.environ["JAVA_HOME"] = str(home/"jdk")
    platform.machine=lambda: "arm64"
    for name in ("free","busy"):
        put(home/"vd"/(name+".ini"),"target=android-35")
        put(home/"vd"/(name+".avd/config.ini"),"image.sysdir.1=system-images/android-35/google_apis/arm64-v8a/")
    put(home/"vd/busy.avd/hardware-qemu.ini.lock")
    put(home/"vd/twin.ini", "path="+str(home/"vd/free.avd"))
    put(root/"platforms/android-35-ext14/android.jar")
    put(root/"platforms/android-Preview/android.jar")
    def fake(*args, **kwargs):
        if args[0]=="nvidia-smi": return "2048"
        if args[-1]=="-accel-check": return "accel:\n0\naccel"
        if args[-1]=="-list-avds": return "busy\nfree\ntwin"
        if args[-1]=="-p": return None
        if args[-1]=="--show-sdk-version": return "27.3"
        if args[-1]=="-version": return "Xcode 27.3"
        if args[-1]=="-checkFirstLaunchStatus": return ""
        if args[-1]=="--json":
            rid="com.apple.CoreSimulator.SimRuntime.iOS-27-3"
            return json.dumps({"runtimes":[dict(identifier=rid,version="27.3",isAvailable=True)],
              "devices":{rid:[dict(udid="12345678-1234-1234-1234-123456789abc",isAvailable=True,state=s)
                               for s in ("Shutdown","Booted")]}})
        raise AssertionError(args)
    command=fake
    system="Darwin"
    probe()
"#;
    let code = format!("{}\n{fixture}", SCAN.split_once("if __name__").unwrap().0);
    #[cfg(windows)]
    let interpreter = std::path::PathBuf::from(std::env::var_os("USERPROFILE").unwrap())
        .join(".local/share/herdr-pool/python/python.exe");
    #[cfg(unix)]
    let interpreter = "python3";
    let output = std::process::Command::new(interpreter)
        .args(["-I", "-S", "-c", &code, "[]"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let inv: Inventory = serde_json::from_slice(&output.stdout).unwrap();
    assert!(inv.validate());
    assert_eq!(inv.devices.iter().filter(|d| d.idle).count(), 2);
    assert_eq!(inv.devices.len(), 3);
    assert_eq!(
        inv.choices(&requirements("android-emulator=35"))[0].len(),
        1
    );
    assert!(inv.devices.iter().any(|d| d.id == "busy" && !d.idle));
    assert!(inv.devices.iter().any(|d| d.id == "free"));
    assert!(inv
        .check(&requirements(
            "jdk=17,android-sdk=35,ios-simulator=27.3,android-emulator=35,tool=javac,tool=adb,tool=emulator"
        ))
        .is_ok());
}

#[cfg(unix)]
#[test]
fn emulator_locks_count_only_while_an_emulator_holds_them() {
    let fixture = r#"
import fcntl
from tempfile import TemporaryDirectory
with TemporaryDirectory() as tmp:
    multi, owner = Path(tmp, "multiinstance.lock"), Path(tmp, "hardware-qemu.ini.lock")
    multi.touch()
    assert not in_use(multi), "left behind by a finished run"
    for mode in (fcntl.LOCK_EX, fcntl.LOCK_SH):
        with multi.open("rb") as emulator:
            fcntl.flock(emulator, mode)
            assert in_use(multi), mode
        assert not in_use(multi), mode
    owner.write_bytes(b"%d\0" % os.getpid())
    assert not in_use(owner), "reused by this process"
    owner.write_bytes(b"4321\0")
    for rows, held in (("    1 init\n 4321 qemu-system-x86", True),
                       ("4321 /sdk/emulator/qemu/qemu-system-aarch64\n14321 sh", True),
                       ("4321 python3\n 5 qemu-system-x86", False),
                       ("14321 qemu-system-x86\n43210 qemu-system-x86", False), (None, True)):
        command = lambda *args, **kwargs: rows
        assert in_use(owner) is held, rows
    command = lambda *args, **kwargs: "1 init"
    for unknown_owner in (b"", b"someone", b"0", b"-1"):
        owner.write_bytes(unknown_owner)
        assert in_use(owner), unknown_owner
    owner.unlink()
    owner.mkdir()
    assert in_use(owner), "not a file"
"#;
    let code = format!("{}\n{fixture}", SCAN.split_once("if __name__").unwrap().0);
    let output = std::process::Command::new("python3")
        .args(["-I", "-S", "-c", &code, "[]"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn jobs_bind_only_the_reserved_device_and_setup_hashes_the_sdk() {
    let mut inv = Inventory::default();
    let req = requirements("ios-simulator=27.3");
    inv.features
        .insert("ios-simulator".into(), ["27.3".into()].into());
    inv.features.insert("xcode".into(), ["27.3".into()].into());
    inv.env
        .insert("DEVELOPER_DIR".into(), "/Xcode's Beta".into());
    for id in ["one", "two"] {
        inv.devices.push(Device {
            idle: true,
            kind: "ios-simulator".into(),
            version: "27.3".into(),
            id: id.into(),
            key: id.into(),
        });
    }
    let held = ["two".into()].into();
    let b = inv.bind(&req, &held).unwrap();
    let mut launch = json!({"env":{"PATH":"/usr/bin"}});
    b.export(&mut launch).unwrap();
    assert_eq!(launch["env"]["HERDR_POOL_IOS_UDID"], "two");
    assert_eq!(launch["env"]["DEVELOPER_DIR"], "/Xcode's Beta");
    let setup = b.setup("true");
    assert!(!setup.contains("two"));
    inv.features.insert("xcode".into(), ["27.4".into()].into());
    assert_ne!(inv.bind(&req, &held).unwrap().setup("true"), setup);
    inv.devices.pop();
    assert!(inv.bind(&req, &held).is_err());
}
