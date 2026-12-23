#!/usr/bin/env bash
# Drives tita on the emulator and prints what both sides saw.
set -u
adb install -r target/echo/echo.apk; adb install -r target/apk/tita.apk
adb logcat -G 16M; adb logcat -c
P=io.github.kihonneko.tita; A=$P/android.app.NativeActivity
alive() { echo "== $1: pid=$(adb shell pidof $P | tr -d '\r')"; adb shell log -t tita "== $1"; }
shot() { adb exec-out screencap -p > /tmp/s.png; convert /tmp/s.png -resize 270x -colors 8 /tmp/s2.png && echo "SHOT $1 $(base64 -w0 /tmp/s2.png)"; }
which convert || sudo apt-get install -y -q imagemagick >/dev/null
adb shell settings put secure immersive_mode_confirmations confirmed
adb shell am start -W -n $A; sleep 8; alive started; shot started
for i in 1 2 3 4 5 6 7 8; do adb shell input keyevent 20; sleep 0.3; done; sleep 1; alive "menu moved"
adb shell input keyevent 66; sleep 8; alive "sending opened"; shot sending
adb shell input keyevent 20; adb shell input keyevent 20; adb shell input keyevent 22; sleep 3; alive "speed changed"
adb shell input keyevent 3; sleep 3; alive "in background"
adb shell am start -W -n $A; sleep 7; alive "back in front"
adb shell input keyevent 4; sleep 3; alive "left sending"
adb logcat -d -v time > /tmp/all.log
echo "######## TRACE"
grep -E "^[0-9-]+ [0-9:.]+ ./(tita|echo) *\(|FATAL|F/libc|F/DEBUG|JNI DETECTED|AndroidRuntime.*kihonneko|kihonneko.*(died|crash|Exception)" /tmp/all.log | cut -c1-240 | awk '/^.*tita.*: screen$/{keep=0} 1' | tail -700
echo "######## END"
adb shell pidof $P >/dev/null
