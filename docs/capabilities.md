# Choose a machine for a job

Ask the pool which computers have the right tools before sending a checkout.
Discovery runs on demand. A plain `run` or `test` skips the SDK probes.

```sh
herdr-pool capabilities
herdr-pool capabilities --tui
herdr-pool capabilities --on studio
herdr-pool capabilities --details
herdr-pool capabilities --on studio,mini --require android-sdk=35,jdk=17 --json
herdr-pool run --require jdk=17 java -version
herdr-pool test --require ios-sdk --shards 1 -- 'xcrun --sdk iphoneos --show-sdk-version'
```

With a Git checkout, the pool sends the current snapshot including local edits
and untracked files. Use `--clean` for HEAD. For an agent or long-running job,
`herdr-pool pull JOB` retrieves changes on a separate branch. Tests return their
status, failure output and any explicitly requested artifacts below.

## Compare computers

In a terminal, `herdr-pool capabilities` prints a comparison and returns.
The table shows sharing per computer, free RAM against total RAM, free
disk space on the home filesystem and free GPU memory. Narrow screens
show additional lines under each computer. Open the full inventory for
all JDK versions.

**Sim** and **AVD** show the highest observed idle simulator or emulator
version. **SDK** reports the newest detected development kit when no idle
device was found. Use `--on studio` in a terminal to see that computer's
inventory, or `--details` for all computers, including older versions, tool
names and reservation counts. With `--require`, discovery limits the checks
to the requested capabilities.

**Ready** means the observed requirements passed and no checked rule
blocked the computer. Check the sharing status before scheduling device
work. The comparison never reserves a device or checks agent logins.

### Browse with the keyboard

Run `herdr-pool capabilities --tui`. Move with the arrows or `j` and `k`.
Press `/` to find computers by name, status, tool or platform and Enter to
apply the search. Enter opens the selected computer. Scroll with the arrows
or Page Up and Page Down. Left and Right switch computers in the detail view.
Esc goes back or clears a search. Press `r` to scan again or `q` to quit.
Navigation and search use the last scan.

Pipes and `HERDR_POOL_PLAIN=1` preserve the original one-line format.
Use `--json` in scripts. An explicit `--tui` without an interactive
terminal prints one comparison. Use `NO_COLOR=1` to keep the layout
without color.

## Reading the result

* Combine requirements with commas or repeat `--require`. Every condition
  applies to each chosen computer, including an explicit `--on` target.
  `--needs` still checks configured tags. The setup command
  `init --share --require` retains its existing list of helper tool names.
* A diagnostic with requirements exits 1 if no observed machine matches.
  In JSON, `matches` describes installed capabilities and observed resources.
  `assessment` can also report `reserved` when another job holds the device.
  `available_devices` counts idle devices. `unreserved_devices` removes
  registered claims. A null count means the pool could not check sharing.
  `compute.ready` checks the current compute policy, load and slots when
  sharing is configured. An agent separately needs its own role and login.
* Diagnostics make no reservation. They include the age of the readiness
  reading in milliseconds. Failed probes appear as unknown. For a failed
  initial selection with requirements, `run --json` and `test --json`
  include the excluded machines and the reason for each.
* Admission checks policy and resources before ranking. At equal pressure,
  a reusable checkout of this repository wins unless you use `--fresh`.
  SDK paths and versions affect the setup marker. The selected computer
  rechecks the requested capabilities before each launch.

| Requirement | Evidence or units |
| --- | --- |
| `os=macos`, `os=linux`, `os=wsl`, `os=windows` | Operating system of the executing shell |
| `arch=arm64`, `arch=x86_64` | Architecture of the executing host |
| `cores=4`, `ram-gib=8`, `free-ram-mib=1024` | Minimum observed CPU count, total memory and estimated available memory, including detected Linux cgroup v2 limits |
| `disk-gib=20` | Minimum free GiB on the home filesystem |
| `tool=cargo` | Executable on the destination PATH. Repeat for multiple tools. This does not start a service or test its credentials. |
| `jdk=17` | JDK major version, with java and javac |
| `android-sdk=35` | Android platform, build tools and detected JDK |
| `android-image=35`, `android-accel` | Installed system image, or positive emulator acceleration check |
| `android-emulator=35` | Matching idle AVD with compatible local image, acceleration and adb installed |
| `android-device=36` | A real device by its API level, connected to the running adb server by cable or wifi and authorized |
| `xcode`, `ios-sdk=27.3` | Ready Xcode and iPhoneOS SDK |
| `ios-runtime=27.3`, `ios-simulator=27.3` | Available iOS runtime, or a matching idle simulator |
| `gpu=nvidia`, `vram-mib=4096`, `cuda` | Successful NVIDIA GPU query, free MiB on one GPU, or GPU plus nvcc on PATH |

Versioned SDK, image, JDK and device checks accept a bare name for any
supported version. A version requests an exact match. The checks for
tools, disk, graphics and SDKs need isolated Python 3 on the destination.
The scanner checks the local environment and common SDK locations. It
doesn't install software, start adb, boot a device or sign in. A WSL
worker needs working tools inside that environment. A Windows installation
alone does not qualify it.

[Windows hosts](../README.md#native-windows-x64) sample processor
utilization over 150 ms and report it in logical cores. Physical memory
comes from the Windows memory API. The scanner checks Windows executables,
`JAVA_HOME`, `ANDROID_HOME` and the per-user Android SDK directory. It
accepts compatible local AVDs with working acceleration and reports
NVIDIA free memory when `nvidia-smi` succeeds. The embedded interpreter
is private to the pool. It does not qualify the machine for Python jobs.

An AVD is idle when no emulator holds its lock files. On macOS and Linux
the files a finished or crashed emulator leaves behind don't count. On
Windows any lock file in the AVD folder still marks it busy.

## Device work

Use the same build on all callers and enable shared compute on each worker.
The worker reserves a device and a compute slot in one conditional write.
For an agent launch it reserves the device with the agent slot. Older
clients can reject a capacity record while someone holds a device.
Manual commands outside the pool and `each` do not participate in this lock.

```sh
herdr-pool test --require ios-simulator=27.3 --shards 1 -- \
  'xcodebuild test -scheme App -destination "id=$HERDR_POOL_IOS_UDID"'
herdr-pool test --require android-sdk=35,jdk=17,android-emulator=35 --shards 1 -- \
  './scripts/test-avd "$HERDR_POOL_ANDROID_AVD"'
```

On a real device, `ANDROID_SERIAL` (and `HERDR_POOL_ANDROID_SERIAL`) names the
reserved one, so adb and Gradle use it without more options:

```sh
herdr-pool test --require android-device,android-sdk=36 --shards 1 -- './gradlew connectedDebugAndroidTest'
```

The host needs a running adb server (`adb devices` starts one) and a device that
accepted its key. Emulators don't count. Your job installs and removes apps
there and has to wake and unlock the screen, so don't use a phone whose app data you
need. A device connected to two computers over wifi can be reserved on each.

Use your own scheme or project script. The destination supplies the selected
device ID or AVD name and the detected `DEVELOPER_DIR`, `JAVA_HOME` and
Android SDK settings as applicable. Setup must leave the device idle. A lane
can keep the device it booted between shards. Its test script is responsible
for waiting for readiness and shutting it down after use. The pool won't
erase or shut down an existing device. A missing device or changed toolchain
blocks the next launch. Losing confirmation of an earlier start retains the
reservation until exit can be established. Check `herdr-pool ls` before retrying.

A macOS agent can explicitly start a Linux test with `test --require os=linux`.
Automatic check forwarding stays within a matching operating system and CPU
architecture. Use the explicit job for simulator control or platform changes.

## Save a report or screenshot

```sh
herdr-pool test --shards 1 --artifact junit.xml --artifacts-dir ./trial-reports -- \
  'pytest --junitxml="$HERDR_POOL_ARTIFACTS/junit.xml"'
```

Each shard receives a new empty directory in its checkout. Put the declared
files directly in it. The example saves `trial-reports/1/junit.xml` locally.
Choose a new destination or omit `--artifacts-dir` to create a private
temporary directory. JSON reports its path as `artifacts_dir`.

Repeat `--artifact NAME` for up to eight simple filenames. The limits are
4 MiB per file and 128 MiB per run. Use non-sensitive test outputs.
The collector rejects links, directories and missing files, checks each
Git blob digest and writes with exclusive creation. It runs after a confirmed
exit, including a failed test, before releasing the checkout. A collection
failure fails the shard. It never requests another execution of that shard.
