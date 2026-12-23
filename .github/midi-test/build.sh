#!/usr/bin/env bash
# Builds the fake adapter and a test copy of tita that accepts it.
set -euo pipefail
cd "$(dirname "$0")/../.."
python3 - <<'PY'
def sub(p, a, b):
    s = open(p).read(); assert a in s, a; open(p, 'w').write(s.replace(a, b, 1))
# Virtual devices instead of USB ones; trace what is received and shown.
sub('src/midi_android.rs', 'const TYPE_USB: i32 = 1;', 'const TYPE_USB: i32 = 2;')
sub('src/midi_android.rs', 'let bytes = buf[..len.min(buf.len())].to_vec();',
    'let bytes = buf[..len.min(buf.len())].to_vec(); log::info!("rx {bytes:02x?} age {:?}", received_at(stamp).elapsed());')
sub('mobile/src/window.rs', 'if self.view.compose() {', 'if self.view.compose() { log::info!("screen\\n{}", self.view.text());')
PY
ABIS=x86_64 mobile/build-apk.sh
BT=$(ls -d "$ANDROID_HOME"/build-tools/* | sort -V | tail -1); PF=$(ls -d "$ANDROID_HOME"/platforms/android-* | sort -V | tail -1)
O=target/echo; rm -rf $O; mkdir -p $O/cls; T=.github/midi-test
javac -source 8 -target 8 -cp "$PF/android.jar" -d $O/cls $T/src/t/midi/Echo.java
"$BT/d8" --min-api 26 --lib "$PF/android.jar" --output $O $(find $O/cls -name '*.class')
"$BT/aapt2" compile --dir $T/res -o $O/res.zip
"$BT/aapt2" link -o $O/u.apk --manifest $T/AndroidManifest.xml -I "$PF/android.jar" $O/res.zip
(cd $O && zip -q u.apk classes.dex)
"$BT/zipalign" -f 4 $O/u.apk $O/a.apk
"$BT/apksigner" sign --ks target/apk/throwaway.keystore --ks-pass pass:android --ks-key-alias tita --out $O/echo.apk $O/a.apk
