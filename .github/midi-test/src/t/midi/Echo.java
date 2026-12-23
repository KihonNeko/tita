package t.midi;

import android.media.midi.*;
import android.util.Log;
import java.io.IOException;

/** A pretend Vail adapter: answers the MIDI-mode request, then keys "ET". */
public class Echo extends MidiDeviceService {
    @Override public MidiReceiver[] onGetInputPortReceivers() {
        return new MidiReceiver[] { new MidiReceiver() {
            @Override public void onSend(byte[] m, int off, int n, long ts) throws IOException {
                StringBuilder s = new StringBuilder("got");
                for (int i = 0; i < n; i++) s.append(String.format(" %02X", m[off + i]));
                Log.i("echo", s.toString());
                if (n == 3 && (m[off] & 0xFF) == 0xB0 && m[off + 1] == 0 && m[off + 2] == 0) {
                    getOutputPortReceivers()[0].send(m, off, n);
                    new Thread(Echo.this::key).start();
                }
            }
        } };
    }

    private void key() {
        try {
            MidiReceiver out = getOutputPortReceivers()[0];
            Thread.sleep(1500);
            int[] holds = {60, 180};
            for (int h : holds) {
                out.send(new byte[] {(byte) 0x90, 0, 0x7F}, 0, 3, System.nanoTime());
                Thread.sleep(h);
                out.send(new byte[] {(byte) 0x80, 0, 0}, 0, 3, System.nanoTime());
                Thread.sleep(260);
            }
        } catch (Exception e) { Log.w("echo", "key", e); }
    }

    @Override public void onDeviceStatusChanged(MidiDeviceStatus st) {
        Log.i("echo", "ports in=" + st.isInputPortOpen(0) + " out=" + st.getOutputPortOpenCount(0));
    }
}
