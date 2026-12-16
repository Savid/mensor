// The fast reader: one UiAutomation, connected once, that writes the screen's elements as uiautomator's XML on
// request. Run by app_process as root or shell, with this jar on CLASSPATH:
//
//   CLASSPATH=reader.jar app_process /system/bin harness.Reader
//
// Protocol, one line each way on stdin and stdout:
//   ready                                  once connected (or `err WHY`, and it exits)
//   dump ALL QUIET_MS MAX_MS               waits at most MAX_MS for the screen to go QUIET_MS without an
//                                          accessibility event, then reads the active window. ALL 1 includes
//                                          the elements that only lay out others.
//   -> ok SETTLED AGE_MS BYTES \n XML      SETTLED 1 when it went quiet; AGE_MS since the last event.
//   -> err WHY
//   ping -> ok
//   tap X Y                                taps, injected as a touch screen would (pixels).
//   swipe X1 Y1 X2 Y2 MS                   presses at X1,Y1, moves to X2,Y2 over MS ms, and lets go.
//   key NAME                               presses and lets go of a key: KEYCODE_BACK, say.
//   text BASE64                            types the UTF-8 text the base64 holds, as `input text` would.
//   mark                                   counts now as the time of the last act, for one done another way.
//   -> ok, or err WHY                      each act is injected as the input dispatcher's, waiting until it is
//                                          handed to the window; the time of the act is kept for `settle`.
//   settle QUIET FIRST MAX [PACKAGE]       waits for the screen to answer the last act: when no accessibility
//                                          event comes within FIRST ms of it, it did not; when one does, until
//                                          QUIET ms pass without another. With PACKAGE, until the active window
//                                          is that package's too. MAX ms after the act it stops either way.
//   -> settled SETTLED AGE_MS              SETTLED 1 when all of that held.
//   setting NAMESPACE KEY                  a setting from the settings provider: global, secure or system.
//   -> value BASE64 | unset                the value's UTF-8 in base64, or unset when it is not set.
//   dump-service NAME ARG...               what `dumpsys NAME ARG...` writes, from the service's own dump.
//   -> text BYTES \n TEXT
//   shot WIDTH HEIGHT QUALITY [X Y W H]    the screen, or the region X,Y WxH of it in pixels, scaled to
//                                          WIDTH x HEIGHT, as a JPEG of that quality.
//   -> jpeg WIDTH HEIGHT BYTES \n JPEG
//   panel MODE                             the physical panels' power: 0 off, 2 on. The display stays on as far as
//   -> ok, or err WHY                      Android knows: apps draw, reads, shots and acts work on a dark panel.
//                                          A wake or a press of the power button lights it again.
// It exits at the end of stdin, or after IDLE_MS without a request.
package harness;

import android.accessibilityservice.AccessibilityServiceInfo;
import android.app.UiAutomation;
import android.content.AttributionSource;
import android.graphics.Bitmap;
import android.graphics.Rect;
import android.os.Binder;
import android.os.Bundle;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Looper;
import android.os.ParcelFileDescriptor;
import android.os.Process;
import android.os.SystemClock;
import android.util.Base64;
import android.view.InputDevice;
import android.view.InputEvent;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;

import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.lang.reflect.Constructor;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;

public final class Reader {
    private static final int FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES = 1;
    // Long: while it is connected the system says accessibility is on, and an app such as Chrome builds its tree only
    // then, seconds after it is told.
    private static final long IDLE_MS = 30 * 60 * 1000;
    private static final int MAX_NODES = 5000;
    private static final int MAX_DEPTH = 100;

    private static final Object LOCK = new Object();
    private static volatile long lastEvent = SystemClock.uptimeMillis();
    private static volatile long lastRequest = SystemClock.uptimeMillis();
    /** When the last act was injected; 0 before any. */
    private static volatile long lastAct = 0;
    /** InputManagerGlobal (or InputManager before Android 14) and its injectInputEvent. */
    private static Object inputManager;
    private static Method injectMethod;
    /** The settings provider, and who this helper is to it. */
    private static Object settingsProvider;
    private static Method settingsCall;
    private static Object attribution;
    /** The injection mode that waits until the event is handed to its window's input channel. */
    private static final int WAIT_FOR_RESULT = 1;
    /** The injection mode that only queues the event. */
    private static final int ASYNC = 0;
    private static final int MAX_SHOT_EDGE = 4096;
    private static final int MAX_TEXT = 4096;

    private static UiAutomation automation;
    private static int count;

    public static void main(String[] args) {
        // The accessibility client makes Handlers on the main Looper, which app_process does not make.
        Looper.prepareMainLooper();
        final OutputStream out = new FileOutputStream(FileDescriptor.out);
        try {
            automation = connect();
        } catch (Throwable e) {
            write(out, "err could not connect: " + oneLine(e) + "\n");
            System.exit(1);
            return;
        }
        automation.setOnAccessibilityEventListener(new UiAutomation.OnAccessibilityEventListener() {
            @Override
            public void onAccessibilityEvent(AccessibilityEvent event) {
                switch (event.getEventType()) {
                    case AccessibilityEvent.TYPE_WINDOW_CONTENT_CHANGED:
                    case AccessibilityEvent.TYPE_WINDOW_STATE_CHANGED:
                    case AccessibilityEvent.TYPE_WINDOWS_CHANGED:
                    case AccessibilityEvent.TYPE_VIEW_SCROLLED:
                        synchronized (LOCK) {
                            lastEvent = SystemClock.uptimeMillis();
                            LOCK.notifyAll();
                        }
                        break;
                    default:
                        break;
                }
            }
        });
        Thread idle = new Thread(new Runnable() {
            @Override
            public void run() {
                while (true) {
                    try {
                        Thread.sleep(30_000);
                    } catch (InterruptedException e) {
                        return;
                    }
                    if (SystemClock.uptimeMillis() - lastRequest > IDLE_MS) {
                        System.exit(0);
                    }
                }
            }
        }, "idle");
        idle.setDaemon(true);
        idle.start();
        write(out, "ready\n");
        Thread requests = new Thread(new Runnable() {
            @Override
            public void run() {
                serve(out);
            }
        }, "requests");
        requests.start();
        Looper.loop();
    }

    /** Answers requests until stdin ends, then exits. */
    private static void serve(OutputStream out) {
        BufferedReader in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        try {
            String line;
            while ((line = in.readLine()) != null) {
                lastRequest = SystemClock.uptimeMillis();
                String[] words = line.trim().split(" ");
                try {
                    if (words[0].equals("ping")) {
                        write(out, "ok\n");
                    } else if (words[0].equals("dump") && words.length == 4) {
                        dump(out, words[1].equals("1"), Long.parseLong(words[2]), Long.parseLong(words[3]));
                    } else if (words[0].equals("dump-service") && words.length >= 2) {
                        String[] args = new String[words.length - 2];
                        System.arraycopy(words, 2, args, 0, args.length);
                        dumpService(out, words[1], args);
                    } else if (words[0].equals("mark") && words.length == 1) {
                        acted();
                        write(out, "ok\n");
                    } else if (words[0].equals("tap") && words.length == 3) {
                        tap(Float.parseFloat(words[1]), Float.parseFloat(words[2]));
                        write(out, "ok\n");
                    } else if (words[0].equals("swipe") && words.length == 6) {
                        swipe(Float.parseFloat(words[1]), Float.parseFloat(words[2]), Float.parseFloat(words[3]),
                                Float.parseFloat(words[4]), Long.parseLong(words[5]));
                        write(out, "ok\n");
                    } else if (words[0].equals("key") && words.length == 2) {
                        key(words[1]);
                        write(out, "ok\n");
                    } else if (words[0].equals("text") && words.length == 2) {
                        String text = new String(Base64.decode(words[1], Base64.DEFAULT), StandardCharsets.UTF_8);
                        write(out, text(text) ? "ok\n" : "err the text has characters no key types\n");
                    } else if (words[0].equals("settle") && (words.length == 4 || words.length == 5)) {
                        settle(out, Long.parseLong(words[1]), Long.parseLong(words[2]), Long.parseLong(words[3]),
                                words.length == 5 ? words[4] : null);
                    } else if (words[0].equals("setting") && words.length == 3) {
                        String value = setting(words[1], words[2]);
                        write(out, value == null ? "unset\n" : "value " + Base64.encodeToString(
                                value.getBytes(StandardCharsets.UTF_8), Base64.NO_WRAP) + "\n");
                    } else if (words[0].equals("panel") && words.length == 2
                            && (words[1].equals("0") || words[1].equals("2"))) {
                        panel(Integer.parseInt(words[1]));
                        write(out, "ok\n");
                    } else if (words[0].equals("shot") && (words.length == 4 || words.length == 8)) {
                        int[] n = new int[words.length - 1];
                        for (int i = 0; i < n.length; i++) {
                            n[i] = Integer.parseInt(words[i + 1]);
                        }
                        shot(out, n);
                    } else {
                        write(out, "err unknown request\n");
                    }
                } catch (Throwable e) {
                    write(out, "err " + oneLine(e) + "\n");
                }
            }
        } catch (Throwable e) {
            // stdin broke: the harness is gone.
        }
        System.exit(0);
    }

    private static Method powerMode;
    private static Object[] panels;

    /**
     * Sets the power of every physical panel, the way scrcpy turns the screen off: SurfaceControl's
     * setDisplayPowerMode, with the tokens from SurfaceControl, or from the system server's DisplayControl since
     * Android 14 took them out of SurfaceControl. The panel goes dark; the display stays on for everything else.
     */
    private static void panel(int mode) throws Exception {
        try {
            if (powerMode == null) {
                Class<?> surface = Class.forName("android.view.SurfaceControl");
                Class<?> source = surface;
                Method ids;
                try {
                    ids = surface.getMethod("getPhysicalDisplayIds");
                } catch (NoSuchMethodException e) {
                    source = displayControl();
                    ids = source.getMethod("getPhysicalDisplayIds");
                }
                Method token = source.getMethod("getPhysicalDisplayToken", long.class);
                long[] all = (long[]) ids.invoke(null);
                Object[] tokens = new Object[all.length];
                for (int i = 0; i < all.length; i++) {
                    tokens[i] = token.invoke(null, all[i]);
                }
                panels = tokens;
                powerMode = surface.getMethod("setDisplayPowerMode", IBinder.class, int.class);
            }
            for (Object token : panels) {
                powerMode.invoke(null, token, mode);
            }
        } catch (Exception e) {
            // A panel that came or went since: look the tokens up again next time.
            powerMode = null;
            panels = null;
            throw e;
        }
    }

    /** The system server's DisplayControl, which needs its own class loader and native library. */
    private static Class<?> displayControl() throws Exception {
        Class<?> factory = Class.forName("com.android.internal.os.ClassLoaderFactory");
        Method create = factory.getDeclaredMethod("createClassLoader", String.class, String.class, String.class,
                ClassLoader.class, int.class, boolean.class, String.class);
        ClassLoader loader = (ClassLoader) create.invoke(null, "/system/framework/services.jar", null, null,
                ClassLoader.getSystemClassLoader(), 0, true, null);
        Class<?> control = loader.loadClass("com.android.server.display.DisplayControl");
        Method load = Runtime.class.getDeclaredMethod("loadLibrary0", Class.class, String.class);
        load.setAccessible(true);
        load.invoke(Runtime.getRuntime(), control, "android_servers");
        return control;
    }

    /** A UiAutomation connected without suppressing the device's own accessibility services. */
    private static UiAutomation connect() throws Exception {
        HandlerThread thread = new HandlerThread("reader");
        thread.start();
        Looper looper = thread.getLooper();
        Class<?> connectionClass = Class.forName("android.app.UiAutomationConnection");
        Class<?> iface = Class.forName("android.app.IUiAutomationConnection");
        Object connection = connectionClass.getDeclaredConstructor().newInstance();
        UiAutomation made = null;
        try {
            Constructor<UiAutomation> c = UiAutomation.class.getDeclaredConstructor(Looper.class, iface);
            c.setAccessible(true);
            made = c.newInstance(looper, connection);
        } catch (NoSuchMethodException e) {
            Class<?> contextClass = Class.forName("android.content.Context");
            Class<?> activityThread = Class.forName("android.app.ActivityThread");
            Object at = activityThread.getMethod("systemMain").invoke(null);
            Object context = activityThread.getMethod("getSystemContext").invoke(at);
            Constructor<UiAutomation> c = UiAutomation.class.getDeclaredConstructor(contextClass, iface);
            c.setAccessible(true);
            made = c.newInstance(context, connection);
        }
        try {
            Method m = UiAutomation.class.getDeclaredMethod("connect", int.class);
            m.setAccessible(true);
            m.invoke(made, FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES);
        } catch (NoSuchMethodException e) {
            Method m = UiAutomation.class.getDeclaredMethod("connect");
            m.setAccessible(true);
            m.invoke(made);
        }
        flags(made, false);
        return made;
    }

    private static void flags(UiAutomation on, boolean all) {
        AccessibilityServiceInfo info = on.getServiceInfo();
        // Not FLAG_RETRIEVE_INTERACTIVE_WINDOWS: it makes the window manager keep an accessibility observer, whose
        // section in `dumpsys window -a` breaks the list of windows the harness's guard reads.
        int flags = (info.flags | AccessibilityServiceInfo.FLAG_REPORT_VIEW_IDS)
                & ~AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS;
        if (all) {
            flags |= AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS;
        } else {
            flags &= ~AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS;
        }
        if (flags != info.flags) {
            info.flags = flags;
            on.setServiceInfo(info);
        }
    }

    // ---- acts ----

    private static void injector() throws Exception {
        if (injectMethod != null) {
            return;
        }
        try {
            Class<?> global = Class.forName("android.hardware.input.InputManagerGlobal");
            inputManager = global.getMethod("getInstance").invoke(null);
            injectMethod = global.getMethod("injectInputEvent", InputEvent.class, int.class);
        } catch (ClassNotFoundException e) {
            Class<?> legacy = Class.forName("android.hardware.input.InputManager");
            inputManager = legacy.getMethod("getInstance").invoke(null);
            injectMethod = legacy.getMethod("injectInputEvent", InputEvent.class, int.class);
        }
    }

    private static void inject(InputEvent event) throws Exception {
        inject(event, WAIT_FOR_RESULT);
    }

    private static void inject(InputEvent event, int mode) throws Exception {
        injector();
        Object done = injectMethod.invoke(inputManager, event, mode);
        if (Boolean.FALSE.equals(done)) {
            throw new IllegalStateException("the input dispatcher refused the event");
        }
    }

    private static void touch(long down, long when, int action, float x, float y) throws Exception {
        MotionEvent.PointerProperties[] props = { new MotionEvent.PointerProperties() };
        props[0].id = 0;
        props[0].toolType = MotionEvent.TOOL_TYPE_FINGER;
        MotionEvent.PointerCoords[] coords = { new MotionEvent.PointerCoords() };
        coords[0].x = x;
        coords[0].y = y;
        coords[0].pressure = action == MotionEvent.ACTION_UP ? 0f : 1f;
        coords[0].size = 1f;
        MotionEvent event = MotionEvent.obtain(down, when, action, 1, props, coords, 0, 0, 1f, 1f, 0, 0,
                InputDevice.SOURCE_TOUCHSCREEN, 0);
        try {
            inject(event);
        } finally {
            event.recycle();
        }
    }

    private static void acted() {
        synchronized (LOCK) {
            lastAct = SystemClock.uptimeMillis();
            LOCK.notifyAll();
        }
    }

    private static void tap(float x, float y) throws Exception {
        long down = SystemClock.uptimeMillis();
        touch(down, down, MotionEvent.ACTION_DOWN, x, y);
        touch(down, SystemClock.uptimeMillis(), MotionEvent.ACTION_UP, x, y);
        acted();
    }

    /** As `input swipe`: a move about every 8 ms along the line, the last at the end, then up. */
    private static void swipe(float x1, float y1, float x2, float y2, long ms) throws Exception {
        long down = SystemClock.uptimeMillis();
        touch(down, down, MotionEvent.ACTION_DOWN, x1, y1);
        long end = down + Math.max(0, ms);
        while (true) {
            long now = SystemClock.uptimeMillis();
            float a = ms <= 0 ? 1f : Math.min(1f, (float) (now - down) / ms);
            touch(down, now, MotionEvent.ACTION_MOVE, x1 + (x2 - x1) * a, y1 + (y2 - y1) * a);
            if (now >= end) {
                break;
            }
            Thread.sleep(Math.min(8, end - now));
        }
        touch(down, SystemClock.uptimeMillis(), MotionEvent.ACTION_UP, x2, y2);
        acted();
    }

    private static void key(String name) throws Exception {
        int code = KeyEvent.keyCodeFromString(name);
        if (code == KeyEvent.KEYCODE_UNKNOWN) {
            throw new IllegalArgumentException("no key " + name);
        }
        long now = SystemClock.uptimeMillis();
        inject(new KeyEvent(now, now, KeyEvent.ACTION_DOWN, code, 0, 0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0,
                0, InputDevice.SOURCE_KEYBOARD));
        inject(new KeyEvent(now, SystemClock.uptimeMillis(), KeyEvent.ACTION_UP, code, 0, 0,
                KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD));
        acted();
    }

    /** As `input text`: the virtual keyboard's events for each character. False when a character has none. */
    private static boolean text(String text) throws Exception {
        if (text.length() > MAX_TEXT) {
            throw new IllegalArgumentException("the text is longer than " + MAX_TEXT);
        }
        KeyEvent[] events = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD).getEvents(text.toCharArray());
        if (events == null) {
            return false;
        }
        // The dispatcher keeps the keys in order: only the last is waited for.
        for (int i = 0; i < events.length; i++) {
            long now = SystemClock.uptimeMillis();
            inject(KeyEvent.changeTimeRepeat(events[i], now, 0, events[i].getFlags()),
                    i == events.length - 1 ? WAIT_FOR_RESULT : ASYNC);
        }
        acted();
        return true;
    }

    private static void settle(OutputStream out, long quiet, long first, long max, String pkg) throws Exception {
        long acted = lastAct == 0 ? SystemClock.uptimeMillis() : lastAct;
        long deadline = acted + max;
        boolean settled;
        while (true) {
            boolean front = pkg == null || pkg.equals(front());
            long now = SystemClock.uptimeMillis();
            long event;
            synchronized (LOCK) {
                event = lastEvent;
            }
            // Nothing since the act: the screen did not answer it within FIRST. Something: it stopped for QUIET.
            long until = event > acted ? event + quiet : acted + first;
            if (front && now >= until) {
                settled = true;
                break;
            }
            if (now >= deadline) {
                settled = false;
                break;
            }
            long step = Math.max(1, Math.min(until - now, deadline - now));
            if (!front) {
                step = Math.min(step, 25);
            }
            synchronized (LOCK) {
                LOCK.wait(step);
            }
        }
        write(out, "settled " + (settled ? 1 : 0) + " " + (SystemClock.uptimeMillis() - lastEvent) + "\n");
    }

    /** The package of the active window, or null. */
    private static String front() {
        AccessibilityNodeInfo root = automation.getRootInActiveWindow();
        if (root == null) {
            return null;
        }
        CharSequence pkg = root.getPackageName();
        return pkg == null ? null : pkg.toString();
    }

    // ---- settings ----

    private static String setting(String namespace, String key) throws Exception {
        if (!namespace.equals("global") && !namespace.equals("secure") && !namespace.equals("system")) {
            throw new IllegalArgumentException("no settings namespace " + namespace);
        }
        if (settingsProvider == null) {
            Object am = Class.forName("android.app.ActivityManager").getMethod("getService").invoke(null);
            Method get = am.getClass().getMethod("getContentProviderExternal", String.class, int.class,
                    IBinder.class, String.class);
            Object holder = get.invoke(am, "settings", 0, new Binder(), "android-harness");
            if (holder == null) {
                throw new IllegalStateException("the settings provider was not found");
            }
            Object provider = holder.getClass().getField("provider").get(holder);
            settingsCall = provider.getClass().getMethod("call", AttributionSource.class, String.class,
                    String.class, String.class, Bundle.class);
            int uid = Process.myUid();
            attribution = new AttributionSource.Builder(uid)
                    .setPackageName(uid == 0 ? "root" : "com.android.shell").build();
            settingsProvider = provider;
        }
        Bundle extras = new Bundle();
        extras.putInt("_user", 0);
        Bundle got = (Bundle) settingsCall.invoke(settingsProvider, attribution, "settings",
                "GET_" + namespace, key, extras);
        return got == null ? null : got.getString("value");
    }

    // ---- services' dumps ----

    private static final int MAX_DUMP = 16 * 1024 * 1024;

    private static void dumpService(OutputStream out, String name, String[] args) throws Exception {
        if (!name.equals("window") && !name.equals("activity")) {
            write(out, "err no dump of " + name + "\n");
            return;
        }
        IBinder service = (IBinder) Class.forName("android.os.ServiceManager").getMethod("getService", String.class)
                .invoke(null, name);
        if (service == null) {
            write(out, "err no service " + name + "\n");
            return;
        }
        ParcelFileDescriptor[] pipe = ParcelFileDescriptor.createPipe();
        final ParcelFileDescriptor readEnd = pipe[0];
        final ByteArrayOutputStream text = new ByteArrayOutputStream(128 * 1024);
        final boolean[] over = { false };
        Thread drain = new Thread(new Runnable() {
            @Override
            public void run() {
                try (InputStream in = new ParcelFileDescriptor.AutoCloseInputStream(readEnd)) {
                    byte[] buf = new byte[64 * 1024];
                    int n;
                    while ((n = in.read(buf)) > 0) {
                        if (text.size() + n > MAX_DUMP) {
                            over[0] = true;
                            continue;
                        }
                        text.write(buf, 0, n);
                    }
                } catch (Exception e) {
                    // The dump ended, or broke: what came is what there is.
                }
            }
        }, "dump");
        drain.start();
        try {
            service.dump(pipe[1].getFileDescriptor(), args);
        } finally {
            pipe[1].close();
        }
        drain.join(10_000);
        if (over[0]) {
            write(out, "err the dump of " + name + " is over " + MAX_DUMP + " bytes\n");
            return;
        }
        byte[] bytes = text.toByteArray();
        String head = "text " + bytes.length + "\n";
        synchronized (out) {
            out.write(head.getBytes(StandardCharsets.UTF_8));
            out.write(bytes);
            out.flush();
        }
    }

    // ---- the screen's pixels ----

    private static void shot(OutputStream out, int[] n) throws Exception {
        int width = n[0];
        int height = n[1];
        int quality = n[2];
        if (width < 1 || height < 1 || width > MAX_SHOT_EDGE || height > MAX_SHOT_EDGE || quality < 1
                || quality > 100) {
            write(out, "err a shot is 1 to " + MAX_SHOT_EDGE + " pixels a side, quality 1 to 100\n");
            return;
        }
        Bitmap taken = automation.takeScreenshot();
        if (taken == null) {
            write(out, "err the screen could not be taken\n");
            return;
        }
        Bitmap soft = taken;
        if (taken.getConfig() == Bitmap.Config.HARDWARE) {
            soft = taken.copy(Bitmap.Config.ARGB_8888, false);
            taken.recycle();
        }
        if (n.length == 7) {
            Rect region = new Rect(n[3], n[4], n[3] + n[5], n[4] + n[6]);
            if (n[5] < 1 || n[6] < 1 || !region.intersect(0, 0, soft.getWidth(), soft.getHeight())) {
                soft.recycle();
                write(out, "err the region is not on the screen\n");
                return;
            }
            Bitmap cut = Bitmap.createBitmap(soft, region.left, region.top, region.width(), region.height());
            if (cut != soft) {
                soft.recycle();
            }
            soft = cut;
        }
        Bitmap scaled = (soft.getWidth() == width && soft.getHeight() == height) ? soft
                : Bitmap.createScaledBitmap(soft, width, height, true);
        ByteArrayOutputStream jpeg = new ByteArrayOutputStream(256 * 1024);
        scaled.compress(Bitmap.CompressFormat.JPEG, quality, jpeg);
        if (scaled != soft) {
            scaled.recycle();
        }
        soft.recycle();
        byte[] bytes = jpeg.toByteArray();
        String head = "jpeg " + width + " " + height + " " + bytes.length + "\n";
        synchronized (out) {
            out.write(head.getBytes(StandardCharsets.UTF_8));
            out.write(bytes);
            out.flush();
        }
    }

    private static void dump(OutputStream out, boolean all, long quiet, long max) throws Exception {
        flags(automation, all);
        long deadline = SystemClock.uptimeMillis() + max;
        boolean settled;
        synchronized (LOCK) {
            while (true) {
                long now = SystemClock.uptimeMillis();
                long age = now - lastEvent;
                if (age >= quiet) {
                    settled = true;
                    break;
                }
                if (now >= deadline) {
                    settled = false;
                    break;
                }
                LOCK.wait(Math.max(1, Math.min(quiet - age, deadline - now)));
            }
        }
        long age = SystemClock.uptimeMillis() - lastEvent;
        AccessibilityNodeInfo root = automation.getRootInActiveWindow();
        if (root == null) {
            write(out, "err no window is active\n");
            return;
        }
        // The window's bounds are its root's: an element's are clipped to them.
        Rect clip = new Rect();
        root.getBoundsInScreen(clip);
        StringBuilder xml = new StringBuilder(64 * 1024);
        xml.append("<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation=\"0\">");
        count = 0;
        node(xml, root, 0, 0, clip);
        xml.append("</hierarchy>");
        byte[] bytes = xml.toString().getBytes(StandardCharsets.UTF_8);
        String head = "ok " + (settled ? 1 : 0) + " " + age + " " + bytes.length + "\n";
        synchronized (out) {
            out.write(head.getBytes(StandardCharsets.UTF_8));
            out.write(bytes);
            out.flush();
        }
    }

    private static void node(StringBuilder xml, AccessibilityNodeInfo n, int index, int depth, Rect clip) {
        if (++count > MAX_NODES || depth > MAX_DEPTH) {
            return;
        }
        Rect bounds = new Rect();
        n.getBoundsInScreen(bounds);
        if (!bounds.intersect(clip)) {
            bounds.setEmpty();
        }
        xml.append("<node");
        attr(xml, "index", Integer.toString(index));
        attr(xml, "text", n.getText());
        attr(xml, "resource-id", n.getViewIdResourceName());
        attr(xml, "class", n.getClassName());
        attr(xml, "package", n.getPackageName());
        attr(xml, "content-desc", n.getContentDescription());
        attr(xml, "hint", n.getHintText());
        attr(xml, "checkable", n.isCheckable());
        attr(xml, "checked", n.isChecked());
        attr(xml, "clickable", n.isClickable());
        attr(xml, "enabled", n.isEnabled());
        attr(xml, "focusable", n.isFocusable());
        attr(xml, "focused", n.isFocused());
        attr(xml, "scrollable", n.isScrollable());
        attr(xml, "long-clickable", n.isLongClickable());
        attr(xml, "password", n.isPassword());
        attr(xml, "selected", n.isSelected());
        attr(xml, "bounds", "[" + bounds.left + "," + bounds.top + "][" + bounds.right + "," + bounds.bottom + "]");
        int children = n.getChildCount();
        if (children == 0) {
            xml.append("/>");
            return;
        }
        xml.append(">");
        for (int i = 0; i < children; i++) {
            AccessibilityNodeInfo child = n.getChild(i);
            if (child != null && child.isVisibleToUser()) {
                node(xml, child, i, depth + 1, clip);
            }
        }
        xml.append("</node>");
    }

    private static void attr(StringBuilder xml, String name, boolean value) {
        attr(xml, name, value ? "true" : "false");
    }

    private static void attr(StringBuilder xml, String name, CharSequence value) {
        xml.append(' ').append(name).append("=\"");
        if (value != null) {
            for (int i = 0; i < value.length(); i++) {
                char c = value.charAt(i);
                switch (c) {
                    case '&': xml.append("&amp;"); break;
                    case '<': xml.append("&lt;"); break;
                    case '>': xml.append("&gt;"); break;
                    case '"': xml.append("&quot;"); break;
                    case '\'': xml.append("&apos;"); break;
                    default:
                        if (c < 0x20) {
                            xml.append("&#").append((int) c).append(';');
                        } else {
                            xml.append(c);
                        }
                }
            }
        }
        xml.append('"');
    }

    private static void write(OutputStream out, String text) {
        try {
            synchronized (out) {
                out.write(text.getBytes(StandardCharsets.UTF_8));
                out.flush();
            }
        } catch (Exception e) {
            System.exit(0);
        }
    }

    private static String oneLine(Throwable e) {
        Throwable root = e;
        while (root.getCause() != null) {
            root = root.getCause();
        }
        String said = root.getClass().getSimpleName() + ": " + root.getMessage();
        return said.replace('\n', ' ');
    }
}
