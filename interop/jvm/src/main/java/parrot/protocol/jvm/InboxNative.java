// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm;

import com.sun.jna.Callback;
import com.sun.jna.Library;
import com.sun.jna.Memory;
import com.sun.jna.NativeLong;
import com.sun.jna.Pointer;
import com.sun.jna.Structure;
import com.sun.jna.ptr.LongByReference;
import com.sun.jna.ptr.NativeLongByReference;
import com.sun.jna.ptr.PointerByReference;
import com.sun.jna.ptr.ShortByReference;

/** JNA needs public fields and public no-argument constructors for C structs. */
public interface InboxNative extends Library {
    @Structure.FieldOrder({"data", "len"})
    class Bytes extends Structure implements Structure.ByValue {
        public Pointer data;
        public NativeLong len = new NativeLong(0);

        public Bytes() {}

        static Bytes view(byte[] bytes) {
            Bytes result = new Bytes();
            if (bytes.length != 0) {
                Memory buffer = new Memory(bytes.length);
                buffer.write(0, bytes, 0, bytes.length);
                result.data = buffer;
            }
            result.len = new NativeLong(bytes.length);
            return result;
        }

        byte[] copy() {
            int size = Math.toIntExact(len.longValue());
            return size == 0 ? new byte[0] : data.getByteArray(0, size);
        }
    }

    @Structure.FieldOrder({"source", "session", "typeKey", "payload", "sequence"})
    class Message extends Structure {
        public Bytes source = new Bytes();
        public Bytes session = new Bytes();
        public Bytes typeKey = new Bytes();
        public Bytes payload = new Bytes();
        public long sequence;
    }

    interface Transition extends Callback {
        int invoke(Bytes state, Message message, Pointer update, Pointer user);
    }

    int pl_inbox_open(byte[] directory, byte[] node, byte[] bind, byte[] actorPath,
                      byte[] tlsDir, Pointer grants, NativeLong grantCount, Bytes initial,
                      NativeLong maxStateBytes, Transition transition, Pointer user,
                      PointerByReference handle, ShortByReference port);
    int pl_inbox_set_state(Pointer update, Bytes next);
    int pl_inbox_transition_trace_v1(Pointer update, byte[] trace);
    int pl_inbox_snapshot(Pointer handle, byte[] buffer, NativeLong capacity,
                          NativeLongByReference size, LongByReference revision);
    int pl_inbox_close(Pointer handle);
}
