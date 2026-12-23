#!/usr/bin/env bash
# Drives tita on the emulator and prints what both sides saw.
set -u
adb install -r target/echo/echo.apk; adb install -r target/apk/tita.apk
adb logcat -G 8M; adb logcat -c
A=io.github.kihonneko.tita/android.app.NativeActivity
adb shell am start -W -n $A; sleep 6
for i in 1 2 3 4 5 6 7 8; do adb shell input keyevent 20; done
adb shell input keyevent 66; sleep 8
echo "--- speed change"; adb shell input keyevent 20; adb shell input keyevent 20; adb shell input keyevent 22; sleep 2
adb shell input keyevent 3; sleep 3
adb shell am start -W -n $A; sleep 6
adb shell input keyevent 4; sleep 3
PID=$(adb shell pidof io.github.kihonneko.tita | tr -d '\r')
adb logcat -d -v time > /tmp/all.log
grep -E "echo +\(|/echo|tita|AndroidRuntime|DEBUG|F/libc|jni|JNI|dlopen|amidi|Midi" /tmp/all.log | grep -v "screen$" > /tmp/t.log
{ echo "PID after test: ${PID:-DEAD}"
  grep -E "echo.*: (got|ports)|tita.*(rx|midi :|panick)|FATAL|SIG(ABRT|SEGV)|JNI DETECTED|UnsatisfiedLink" /tmp/all.log | cut -c1-220 | head -70
  echo "--- adapter lines on screen"; grep -oE "(Adapter|Decoded|Input) .*" /tmp/all.log | sort | uniq -c | head -20; } | tee /tmp/sum.txt
python3 - <<'PY'
s = open('/tmp/sum.txt').read()
for i in range(0, min(len(s), 12000), 3000):
    print('::notice::' + s[i:i+3000].replace('%', '%25').replace('\r', '').replace('\n', '%0A'))
PY
[ -n "$PID" ]
