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
    phones=lambda: None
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
        .args(["-I", "-S", "-c", &code, "[]", "[]"])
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
        .args(["-I", "-S", "-c", &code, "[]", "[]"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_connected_phone_is_a_device_and_an_emulator_is_not() {
    let fixture = r#"
import threading
usb, wifi, tv, off = "R5CT1", "adb-R5CT1-x._adb-tls-connect._tcp", "192.0.2.7:5555", "OFF1"
props = {usb: "36\nR5CT1\nqemu=\n", wifi: "36\nR5CT1\nqemu=\n", tv: "34\nTV9\nqemu=\n", "192.0.2.8:5555": "35\nE\nqemu=1\n"}
rows = [f"{wifi} device product:p", "emulator-5554 device", "192.0.2.8:5555 device", f"{tv} device", f"{off} unauthorized", f"{usb} device usb:1-1"]
asked = []
def serve(server):
    while True:
        c, _ = server.accept()
        with c:
            serial = None
            while head := c.recv(4, socket.MSG_WAITALL):
                service = c.recv(int(head, 16), socket.MSG_WAITALL).decode()
                asked.append(service)
                c.sendall(b"OKAY")
                if service == "host:devices-l":
                    text = "\n".join(rows).encode()
                    c.sendall(b"%04x" % len(text) + text)
                elif service.startswith("host:transport:"):
                    serial = service[15:]
                    continue
                else:
                    c.sendall(props[serial].encode())
                break
server = socket.create_server(("127.0.0.1", 0))
os.environ["ANDROID_ADB_SERVER_PORT"] = str(server.getsockname()[1])
threading.Thread(target=serve, args=(server,), daemon=True).start()
phones()
assert sorted((d["id"], d["version"]) for d in devices) == [(tv, "34"), (usb, "36")], devices
assert not unknown and features["android-device"] == {"34", "36"}
assert all(s.startswith(("host:devices-l", "host:transport:", "shell:getprop ")) for s in asked), asked
# An ignored phone is left out by cable, wifi or address. Only an address has to be asked whose it is.
for skip, left, quiet in (("R5CT1", [tv], (usb, wifi)), ("TV9", [usb], ()), ("OFF1", [tv, usb], (off,))):
    devices.clear(); features.clear(); asked.clear()
    ignored = {skip}
    phones()
    assert sorted(d["id"] for d in devices) == left, (skip, devices)
    assert not any(s == "host:transport:" + q for s in asked for q in quiet), asked
ignored = {"OFF1"}
devices.clear(); features.clear(); rows[:] = [f"{off} unauthorized"]
phones()
assert not unknown and not devices, "ignored, so not in doubt"
ignored = set()
devices.clear(); features.clear(); rows[:] = [f"{off} unauthorized"]
phones()
assert unknown == {"android-device"} and not devices
unknown.clear()
free = socket.create_server(("127.0.0.1", 0))
os.environ["ANDROID_ADB_SERVER_PORT"] = str(free.getsockname()[1])
free.close()
phones()
assert not unknown and not devices, "no adb server"
"#;
    let code = format!("{}\n{fixture}", SCAN.split_once("if __name__").unwrap().0);
    #[cfg(windows)]
    let interpreter = std::path::PathBuf::from(std::env::var_os("USERPROFILE").unwrap())
        .join(".local/share/herdr-pool/python/python.exe");
    #[cfg(unix)]
    let interpreter = "python3";
    let output = std::process::Command::new(interpreter)
        .args(["-I", "-S", "-c", &code, "[]", "[]"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_job_gets_its_phone_as_the_adb_default() {
    let mut inv = Inventory::default();
    let req = requirements("android-device");
    inv.features
        .insert("android-device".into(), ["36".into()].into());
    inv.devices.push(Device {
        idle: true,
        kind: "android-device".into(),
        version: "36".into(),
        id: "192.0.2.7:5555".into(),
        key: "a".repeat(64),
    });
    assert!(req.device() && inv.validate());
    let mut launch = json!({"env":{"PATH":"/usr/bin"}});
    inv.bind(&req, &["a".repeat(64)].into())
        .unwrap()
        .export(&mut launch)
        .unwrap();
    for key in ["HERDR_POOL_ANDROID_SERIAL", "ANDROID_SERIAL"] {
        assert_eq!(launch["env"][key], "192.0.2.7:5555");
    }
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

fn android(kind: &str, version: &str, id: &str, idle: bool) -> Device {
    let key = format!("{:x>64}", id.bytes().map(|b| format!("{b:x}")).collect::<String>()).replace('x', "0");
    Device { idle, kind: kind.into(), version: version.into(), id: id.into(), key }
}

#[test]
fn android_means_a_phone_first_and_otherwise_an_emulator() {
    for s in ["android=yes", "android=36,android=35", "android,android-device", "android=36,android-emulator=36"] {
        assert!(Requirements::parse(s.split(',')).is_err(), "{s}");
    }
    let mut sdk = requirements("android");
    sdk.include_sdk_command("adb");
    assert!(sdk.checks_tool("adb"));
    let mut inv = Inventory {
        devices: vec![
            android(AVD, "35", "Pixel_35", true),
            android(AVD, "36", "Busy_36", false),
            android(AVD, "36", "Pixel_36", true),
            android(PHONE, "36", "R5CT1", true),
        ],
        ..Inventory::default()
    };
    assert!(inv.validate());
    let keys = |ids: &[&str]| -> Vec<String> {
        ids.iter().map(|id| inv.devices.iter().find(|d| d.id == *id).unwrap().key.clone()).collect()
    };
    let (any, exact, old) = (requirements("android"), requirements("android=36"), requirements("android=35"));
    assert!(any.device() && any.either_android() && any.may_use_phone());
    assert_eq!(inv.choices(&any), [keys(&["R5CT1", "Pixel_35", "Pixel_36"])]);
    assert_eq!(inv.choices(&exact), [keys(&["R5CT1", "Pixel_36"])]);
    assert_eq!(inv.androids(&old), (vec![], keys(&["Pixel_35"])));
    // The explicit kinds stay what they were.
    assert_eq!(inv.androids(&requirements("android-device")), (keys(&["R5CT1"]), vec![]));
    assert_eq!(inv.choices(&requirements("android-emulator=36")), [keys(&["Pixel_36"])]);
    assert!(!requirements("android-emulator").may_use_phone());
    assert_eq!(inv.evaluate(&requirements("android=34")).unwrap_err().0, "missing");
    let mut cap = Capacity { devices: keys(&["R5CT1"]).into_iter().collect(), ..Capacity::default() };
    assert_eq!(inv.assessment(&exact, Some(&cap)), "ready");
    cap.devices.extend(keys(&["Pixel_36"]));
    assert_eq!(inv.assessment(&exact, Some(&cap)), "reserved");
    // One kind that can't be checked doesn't rule out the other.
    inv.unknown.insert(AVD.into());
    assert!(inv.check(&exact).is_ok());
    assert_eq!(inv.evaluate(&requirements("android=34")).unwrap_err().0, "unknown");
}

#[test]
fn a_flexible_job_learns_which_android_it_got() {
    let inv = Inventory {
        devices: vec![android(PHONE, "36", "R5CT1", true), android(AVD, "35", "Pixel_35", true)],
        features: [(AVD.into(), ["35".into()].into())].into(),
        ..Inventory::default()
    };
    let bind = |req: &str, at: usize| {
        let mut launch = json!({"env":{}});
        let keys = [inv.devices[at].key.clone()].into();
        inv.bind(&requirements(req), &keys).unwrap().export(&mut launch).unwrap();
        launch["env"].clone()
    };
    assert_eq!(
        bind("android", 0),
        json!({"ANDROID_SERIAL":"R5CT1", "HERDR_POOL_ANDROID_API":"36", "HERDR_POOL_ANDROID_SERIAL":"R5CT1",
               "HERDR_POOL_ANDROID_TARGET":"android-device"})
    );
    assert_eq!(
        bind("android=35", 1),
        json!({"HERDR_POOL_ANDROID_API":"35", "HERDR_POOL_ANDROID_AVD":"Pixel_35",
               "HERDR_POOL_ANDROID_TARGET":"android-emulator"})
    );
    assert_eq!(bind("android-emulator", 1), json!({"HERDR_POOL_ANDROID_AVD":"Pixel_35"}));
    assert!(inv.bind(&requirements("android=35"), &[inv.devices[0].key.clone()].into()).is_err());
}

#[test]
fn a_phone_held_through_one_computer_is_reserved_on_the_others() {
    let phone = android(PHONE, "36", "R5CT1", true);
    let avd = android(AVD, "36", "Pixel_36", true);
    let held: BTreeSet<_> = [phone.key.clone(), avd.key.clone()].into();
    let hosts = [vec![phone.clone(), avd.clone()], vec![avd]].map(|devices| Inventory { devices, ..Inventory::default() });
    let mut caps = [Capacity::default(), Capacity::default()];
    share_phones(hosts.iter().zip(&mut caps), &held);
    // AVD keys come from paths. The same one elsewhere is another emulator.
    assert!(caps.iter().all(|cap| cap.devices == [phone.key.clone()].into()));
}

#[cfg(unix)]
#[test]
fn the_scan_looks_for_both_kinds_of_android() {
    let check = r#"
assert want("android-device") and want("android-emulator") and not want("ios-simulator") and not want("gpu")
"#;
    let code = format!("{}\n{check}", SCAN.split_once("if __name__").unwrap().0);
    let output = std::process::Command::new("python3")
        .args(["-I", "-S", "-c", &code, r#"["android=36"]"#, "[]"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}
