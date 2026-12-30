# Choose a machine for a job

Ask the pool which computers have the right tools before sending a checkout.
Discovery runs on demand. A plain `run` or `test` skips the SDK probes.

```sh
hp capabilities
hp capabilities --tui
hp capabilities --on studio
hp capabilities --details
hp capabilities --on studio,mini --require android-sdk=35,jdk=17 --json
hp run --require jdk=17 java -version
hp test --require ios-sdk --shards 1 -- 'xcrun --sdk iphoneos --show-sdk-version'
```

With a Git checkout, the pool sends the current snapshot including local edits
and untracked files. Use `--clean` for HEAD. For an agent or long-running job,
`hp pull JOB` retrieves changes on a separate branch. Tests return their
status, failure output and any explicitly requested artifacts below.

## Compare computers

In a terminal, `hp capabilities` prints a comparison and returns.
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

Run `hp capabilities --tui`. Move with the arrows or `j` and `k`.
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
| `android`, `android=36` | Either of the two above. Free real devices are used first, then idle AVDs |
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
hp test --require ios-simulator=27.3 --shards 1 -- \
  'xcodebuild test -scheme App -destination "id=$HERDR_POOL_IOS_UDID"'
hp test --require android-sdk=35,jdk=17,android-emulator=35 --shards 1 -- \
  './scripts/test-avd "$HERDR_POOL_ANDROID_AVD"'
```

On a real device, `ANDROID_SERIAL` (and `HERDR_POOL_ANDROID_SERIAL`) names the
reserved one, so adb and Gradle use it without more options:

```sh
hp test --require android-device,android-sdk=36 --shards 1 -- './gradlew connectedDebugAndroidTest'
```

The host needs a running adb server (`adb devices` starts one) and a device that
accepted its key. Emulators don't count. Your job installs and removes apps
there and has to wake and unlock the screen, so don't use a phone whose app data you
need. Keep that one out of the pool:

### Leave a phone out

```toml
# ~/.config/herdr-pool/config.toml
[defaults]
ignore_phones = ["R5CT1ABCDEF"]
```

The pool never lists or reserves an ignored phone, on any computer it is connected
to, by cable or wifi, not even with `--on`. It stays connected to adb. The name is
its hardware serial: `adb -s <phone> shell getprop ro.serialno`, with the phone as
`adb devices` shows it. A wifi address or name is refused, because it changes.

The list belongs to the computer that starts the job. Repeat it on every computer
where you or your agents run `hp`. It only covers what the pool hands out: a script
that calls adb or Gradle without `ANDROID_SERIAL` can still reach the phone.

### Real devices first, then emulators

`android` accepts either kind, and `android=36` only that API level. It works on
`run` and `test`, and can't be combined with `android-device` or
`android-emulator`, which still mean only that kind.

```sh
hp run --require android ./scripts/android-smoke
hp test --require android,android-sdk=36,jdk=17 --shards 3 -- './scripts/android-shard {shard} {total}'
```

The pool uses every matching free phone it has room for, on any selected
computer, before the first emulator. One job takes a phone if there is one. Three
shards with one phone run on that phone and two emulators at the same time, if
there are two idle AVDs with room. Tags, pauses, job limits, load and memory
rules come first: a phone on a full or excluded computer isn't used.
With fewer free devices than shards, the lanes that did start share the shards.
Without `--shards` there are at most as many lanes as computers with room, and
one computer can run several of them. `--each` gives every computer one device.

The command learns what it got:

| Variable | Real device | Emulator |
| --- | --- | --- |
| `HERDR_POOL_ANDROID_TARGET` | `android-device` | `android-emulator` |
| `HERDR_POOL_ANDROID_API` | its API level | API version of its image |
| `HERDR_POOL_ANDROID_SERIAL`, `ANDROID_SERIAL` | adb serial | not set by the pool |
| `HERDR_POOL_ANDROID_AVD` | not set by the pool | AVD name |

A phone is ready for adb. An AVD is only reserved: the script has to boot it, wait
for it and shut it down. Set `ANDROID_SERIAL` to that emulator too, because a phone or another
shard's emulator may be connected to the same computer:

```sh
#!/bin/sh
# scripts/android-shard SHARD TOTAL
set -eu
if [ "$HERDR_POOL_ANDROID_TARGET" = android-emulator ]; then
  port=$((5554 + 2 * $1)) # even, and different for each shard
  export ANDROID_SERIAL="emulator-$port"
  emulator -avd "$HERDR_POOL_ANDROID_AVD" -port "$port" -no-window -no-snapshot-save &
  trap 'adb emu kill; wait' EXIT
  adb wait-for-device shell 'until [ "$(getprop sys.boot_completed)" = 1 ]; do sleep 1; done'
fi
./gradlew connectedDebugAndroidTest \
  -Pandroid.testInstrumentationRunnerArguments.numShards="$2" \
  -Pandroid.testInstrumentationRunnerArguments.shardIndex="$(($1 - 1))"
```

### A phone for a script that already runs

`run` and `test` start work where there is room, so they don't start it on a
full computer. A script that is running there anyway would then boot an emulator
beside an idle phone. Put `hp phone` in front of the part that needs Android:

```sh
hp phone -- ./scripts/android-smoke
hp phone --only --api 36 -- ./gradlew connectedDebugAndroidTest
```

The command runs in the same folder with the same stdin and stdout. Nothing is
copied. If this computer has a free phone, `ANDROID_SERIAL` and the variables
above name it, and it stays reserved on every computer until the command ends. Otherwise
`HERDR_POOL_ANDROID_TARGET` is `android-emulator` and the script boots its own:
unlike with `--require android`, no AVD is chosen or reserved. With `--only` it
exits 75 instead.

It counts as one job on this computer but doesn't wait for load, memory or a
free slot. A pause and `ignore_phones` still apply. `ANDROID_ADB_SERVER_PORT` is
unset for a phone, because the phone is on the usual adb server.

### One phone on several computers

A phone connected to two computers over wifi counts once. The pool recognizes it by
its hardware serial, for `android` and `android-device` alike. A job that takes
one also marks it on every other computer that shares, so it is reserved there as
well, even for a caller that only knows that computer. A mark takes no job slot.
If two callers claim the phone at the same moment, one of them gets it and the other
takes another device or reports that all are reserved. If a connected computer's
reservations can't be read, the phone isn't used.

A test removes its marks when it ends. After a `run` job ends, the next
`hp wait`, `rm`, `run` or `test` that reaches both computers does. A caller that
can't reach the job's computer keeps the phone reserved for up to 24 hours.

The computer that starts the job must reach the others to mark them. Two callers
that take the phone through computers neither of which the other can reach
aren't kept apart. Use the same version everywhere: older ones don't mark phones,
and count a mark as a job. `hp capabilities` lists the phone under each computer
it is connected to.

Use your own scheme or project script. The destination supplies the selected
device ID or AVD name and the detected `DEVELOPER_DIR`, `JAVA_HOME` and
Android SDK settings as applicable. Setup must leave the device idle. A lane
can keep the device it booted between shards. Its test script is responsible
for waiting for readiness and shutting it down after use. The pool won't
erase or shut down an existing device. A missing device or changed toolchain
blocks the next launch. Losing confirmation of an earlier start retains the
reservation until exit can be established. Check `hp ls` before retrying.

A macOS agent can explicitly start a Linux test with `test --require os=linux`.
Automatic check forwarding stays within a matching operating system and CPU
architecture. Use the explicit job for simulator control or platform changes.

## Save a report or screenshot

```sh
hp test --shards 1 --artifact junit.xml --artifacts-dir ./trial-reports -- \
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
