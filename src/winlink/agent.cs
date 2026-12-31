using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text;
using System.Windows.Forms;

// ManifestOS: opens Windows apps for the Linux side and keeps their windows usable there (generated; do not edit).
//
// It runs in the one session every app shares. FreeRDP shows each window of that session as a window of its own.
// The Linux side puts requests in link/in, and this answers in link/out.
static class Agent {
    delegate bool EnumProc(IntPtr w, IntPtr l);
    delegate void EventProc(IntPtr hook, uint ev, IntPtr w, int obj, int child, uint thread, uint time);
    [DllImport("user32")] static extern bool EnumWindows(EnumProc p, IntPtr l);
    [DllImport("user32")] static extern bool IsWindowVisible(IntPtr w);
    [DllImport("user32")] static extern bool IsWindow(IntPtr w);
    [DllImport("user32")] static extern bool ShowWindow(IntPtr w, int how);
    [DllImport("user32")] static extern bool SetForegroundWindow(IntPtr w);
    [DllImport("user32")] static extern uint GetWindowThreadProcessId(IntPtr w, out int pid);
    [DllImport("user32", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr w, StringBuilder s, int n);
    [DllImport("user32", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr w, StringBuilder s, int n);
    [DllImport("user32")] static extern bool GetWindowRect(IntPtr w, out Rect r);
    [DllImport("user32")] static extern IntPtr SetWinEventHook(uint a, uint b, IntPtr m, EventProc p, uint pid, uint thread, uint flags);
    [DllImport("dwmapi")] static extern int DwmGetWindowAttribute(IntPtr w, int a, out int v, int n);
    [DllImport("kernel32", SetLastError = true)] static extern IntPtr CreateToolhelp32Snapshot(uint f, uint pid);
    [DllImport("kernel32", CharSet = CharSet.Unicode)] static extern bool Process32FirstW(IntPtr s, ref Entry e);
    [DllImport("kernel32", CharSet = CharSet.Unicode)] static extern bool Process32NextW(IntPtr s, ref Entry e);
    [DllImport("kernel32")] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32")] static extern bool AttachConsole(int pid);
    [DllImport("kernel32", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr CreateFileW(string n, uint a, uint share, IntPtr s, uint how, uint f, IntPtr t);
    [DllImport("kernel32", CharSet = CharSet.Unicode)] static extern bool ReadConsoleOutputCharacterW(IntPtr h, StringBuilder s, uint n, uint at, out uint got);
    [DllImport("wtsapi32", CharSet = CharSet.Unicode)] static extern bool WTSEnumerateSessionsW(IntPtr s, int r, int v, out IntPtr info, out int n);
    [DllImport("wtsapi32", CharSet = CharSet.Unicode)] static extern bool WTSQuerySessionInformationW(IntPtr s, int id, int what, out IntPtr buf, out int n);
    [DllImport("wtsapi32")] static extern bool WTSLogoffSession(IntPtr s, int id, bool wait);
    [DllImport("wtsapi32")] static extern void WTSFreeMemory(IntPtr p);
    [StructLayout(LayoutKind.Sequential)] struct Rect { public int L, T, R, B; }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct Entry {
        public uint Size, Usage; public int Pid; public IntPtr Heap; public uint Module, Threads; public int Parent; public int Pri; public uint Flags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)] public string Name; }
    [StructLayout(LayoutKind.Sequential)] struct Session { public int Id; public IntPtr Name; public int State; }

    class Request { public string Id; public bool Shown, Up, Script; public DateTime Quiet = DateTime.UtcNow; public bool Done; }
    class Con { public DateTime Since; public bool Settled; }

    static string dir; static EventProc keep; static System.Threading.Mutex one; static int opening;
    static int me = Process.GetCurrentProcess().Id, session = Process.GetCurrentProcess().SessionId;
    static Dictionary<string, Request> requests = new Dictionary<string, Request>();
    static Dictionary<int, string> owner = new Dictionary<int, string>();     // process -> request
    static HashSet<int> asked = new HashSet<int>();                           // consoles somebody opened on purpose
    static Dictionary<IntPtr, Con> consoles = new Dictionary<IntPtr, Con>();
    static string last; static DateTime busy = DateTime.UtcNow, beat;

    static void Log(string s) { try { File.AppendAllText(Path.Combine(dir, "agent.log"), DateTime.Now.ToString("HH:mm:ss.fff ") + s + "\n"); } catch { } }
    static void Say(string id, string s) { try { File.WriteAllText(Path.Combine(dir, "out", id), s + "\n"); } catch (Exception e) { Log("status: " + e.Message); } }
    static string Class(IntPtr w) { var s = new StringBuilder(256); GetClassName(w, s, 256); return s.ToString(); }
    static int Pid(IntPtr w) { int p; GetWindowThreadProcessId(w, out p); return p; }

    [DllImport("user32")] static extern bool SetProcessDPIAware();
    [STAThread] static int Main(string[] a) {
        if (a.Length == 2 && a[0] == "--says") return Says(int.Parse(a[1]));
        dir = a[0]; SetProcessDPIAware();      // or every size is as if at 100%
        bool first; one = new System.Threading.Mutex(true, "ManifestOS", out first); if (!first) return 0;   // connecting again starts another
        Others();
        keep = Seen; SetWinEventHook(0x8002, 0x8002, IntPtr.Zero, keep, 0, 0, 0);   // EVENT_OBJECT_SHOW
        front = delegate(IntPtr hook, uint ev, IntPtr w, int obj, int child, uint thread, uint time) { Over(over); if (w != IntPtr.Zero) lock (gate) rising[w] = DateTime.UtcNow; }; SetWinEventHook(3, 3, IntPtr.Zero, front, 0, 0, 0);      // EVENT_SYSTEM_FOREGROUND
        moved = Moved; SetWinEventHook(0x800B, 0x800B, IntPtr.Zero, moved, 0, 0, 0);   // EVENT_OBJECT_LOCATIONCHANGE
        var slow = new System.Threading.Thread((System.Threading.ThreadStart)delegate { for (;;) { try { Tick(); } catch (Exception e) { Log("" + e); } wake.WaitOne(200); } });
        slow.SetApartmentState(System.Threading.ApartmentState.STA); slow.IsBackground = true;
        SystemParametersInfo(0x2001, 0, IntPtr.Zero, 2);      // SPI_SETFOREGROUNDLOCKTIMEOUT: the person at the desktop decides
        ui = new Control(); ui.CreateControl(); var h = ui.Handle;
        var drags = new System.Threading.Thread(Drags); drags.IsBackground = true; drags.Start();
        Log("up in session " + session); slow.Start(); Menu();
        Application.Run(); return 0;
    }

    // What's in the Start menu belongs in the menu there, as soon as an installer puts it here.
    static readonly List<FileSystemWatcher> menus = new List<FileSystemWatcher>();
    static void Menu() {
        foreach (var f in new[] { Environment.SpecialFolder.CommonPrograms, Environment.SpecialFolder.Programs }) try {
            var m = new FileSystemWatcher(Environment.GetFolderPath(f), "*.lnk") { IncludeSubdirectories = true, NotifyFilter = NotifyFilters.FileName };
            FileSystemEventHandler on = delegate { try { File.WriteAllText(Path.Combine(dir, "menu"), DateTime.Now + "\n"); } catch (Exception e) { Log("menu: " + e.Message); } };
            m.Created += on; m.Deleted += on; m.Renamed += delegate { on(null, null); }; m.EnableRaisingEvents = true; menus.Add(m);
        } catch (Exception e) { Log("menu: " + e.Message); }
    }

    // Any other session of this account: a client edition has room for one.
    static void Others() {
        IntPtr info; int n; if (!WTSEnumerateSessionsW(IntPtr.Zero, 0, 1, out info, out n)) return;
        for (int i = 0; i < n; i++) {
            var s = (Session)Marshal.PtrToStructure(new IntPtr(info.ToInt64() + i * Marshal.SizeOf(typeof(Session))), typeof(Session));
            IntPtr b; int len; if (s.Id == session || s.Id == 0 || !WTSQuerySessionInformationW(IntPtr.Zero, s.Id, 5, out b, out len)) continue;
            string user = Marshal.PtrToStringUni(b); WTSFreeMemory(b);
            if (user == Environment.UserName) { Log("signing out session " + s.Id); WTSLogoffSession(IntPtr.Zero, s.Id, false); }
        }
        WTSFreeMemory(info);
    }

    // Has the console of that process anything written in it? In a process of its own: a console that closes takes everyone attached along.
    static int Says(int pid) {
        if (!AttachConsole(pid)) return 0;
        IntPtr h = CreateFileW("CONOUT$", 0xC0000000, 3, IntPtr.Zero, 3, 0, IntPtr.Zero);
        var s = new StringBuilder(20000); uint got; ReadConsoleOutputCharacterW(h, s, 16000, 0, out got);
        return s.ToString().Trim().Length > 0 ? 1 : 0;
    }

    // Where the client says a window is, Windows moves it, and what's in it by as much again:
    // out of sight, for a dialog that doesn't lay itself out anew. So that goes back.
    class Place { public Point At; public int W, H, Again; public DateTime Last; public bool Placed; public Dictionary<IntPtr, Point> In = new Dictionary<IntPtr, Point>(); }
    [StructLayout(LayoutKind.Sequential)] struct Point { public int X, Y; }
    [DllImport("user32")] static extern bool ClientToScreen(IntPtr w, ref Point p);
    [DllImport("user32")] static extern IntPtr GetWindow(IntPtr w, uint what);
    [DllImport("user32")] static extern bool SetWindowPos(IntPtr w, IntPtr after, int x, int y, int cx, int cy, uint f);
    [DllImport("user32")] static extern bool RedrawWindow(IntPtr w, IntPtr r, IntPtr g, uint f);
    static EventProc moved; static Dictionary<IntPtr, Place> places = new Dictionary<IntPtr, Place>();
    static Place Look(IntPtr w) {
        var p = new Place(); Rect r; ClientToScreen(w, ref p.At); if (GetWindowRect(w, out r)) { p.W = r.R - r.L; p.H = r.B - r.T; }
        for (IntPtr k = GetWindow(w, 5); k != IntPtr.Zero; k = GetWindow(k, 2)) if (GetWindowRect(k, out r)) p.In[k] = new Point { X = r.L - p.At.X, Y = r.T - p.At.Y };
        return p;
    }
    // The desktop says where it put a window, and Windows moves it there. Of one that can't be resized Windows doesn't
    // tell the client the invisible frame, so it ends up that much further or smaller, the client says so again, and it
    // slides off to the right. With the frame of one that can be resized it's told. Only once it slides: until it's on the screen,
    // the desktop is to know it as one with a fixed size, or it's tiled. The inside stays as large as it was.
    static bool Slides(IntPtr w, int dx, int dy, Place was, Place now) {
        int style = GetWindowLong(w, -16); Rect all, seen, a, b;
        int less = was.W - now.W, lower = was.H - now.H; bool cut = less > 3 && less <= 80 && lower >= -3 && lower <= 80, same = Math.Abs(less) <= 3 && Math.Abs(lower) <= 3;
        if (!cut && !same || (style & 0x40000) != 0 || (style & 0xC00000) != 0xC00000 || IsZoomed(w) || GetAsyncKeyState(1) < 0) return false;
        if (!GetWindowRect(w, out all) || DwmGetWindowAttribute(w, 9, out seen, 16) != 0 || seen.R <= seen.L) return false;
        int l = seen.L - all.L, t = seen.T - all.T; if (l <= 0 || same && (Math.Abs(dx - l) > 3 || Math.Abs(dy - t) > 3)) return false;
        GetClientRect(w, out a); SetWindowLong(w, -16, style | 0x40000); SetWindowPos(w, IntPtr.Zero, 0, 0, 0, 0, 0x37); GetClientRect(w, out b);
        SetWindowPos(w, IntPtr.Zero, all.L - l, all.T - t, was.W + a.R - b.R, was.H + a.B - b.B, 0x34);
        Size(w).Fixed = true; Log("window " + w + " kept from sliding"); return true;
    }
    // Some programs move a window themselves while it's dragged, as Inventor does with its panels. The desktop doesn't hear of that and leaves
    // it where it is. So once a window follows the pointer, its program gets to see the button let go, and Windows takes over, which the
    // desktop does hear of. Not when the press was in another window: then something's being pulled out of that one.
    // For Windows all windows are in the same corner, so a panel that can dock would do that if it was let go. Those get to see Escape,
    // which calls it off. Others don't, as it can close a window as well.
    [StructLayout(LayoutKind.Sequential)] struct Input { public int Size, Flags; public IntPtr Active, Focus, Capture, Menu, Moving, Caret; public Rect At; }
    [DllImport("user32")] static extern bool GetGUIThreadInfo(uint thread, ref Input i);
    [DllImport("user32")] static extern bool GetCursorPos(out Point p);
    [DllImport("user32")] static extern bool ScreenToClient(IntPtr w, ref Point p);
    [DllImport("user32")] static extern bool GetLayeredWindowAttributes(IntPtr w, out uint key, out byte alpha, out uint f);
    static bool Docks(IntPtr w) { return Class(w).StartsWith("Afx:MiniFrame"); }
    // Called off like that, the panel stays see-through, and what shows where it would dock stays on the screen.
    static void Tidy(IntPtr w) {
        uint key, f; byte alpha; if (GetLayeredWindowAttributes(w, out key, out alpha, out f) && f == 2 && alpha < 255) SetLayeredWindowAttributes(w, 0, 255, 2);
        IntPtr of = GetWindow(w, 4); int pid = Pid(w); if (of == IntPtr.Zero) return;
        EnumWindows(delegate(IntPtr o, IntPtr l) {
            if (o != w && IsWindowVisible(o) && GetWindow(o, 4) == of && Pid(o) == pid && (GetWindowLong(o, -16) & 0xC00000) == 0 && Class(o).StartsWith("Afx:") && GetLayeredWindowAttributes(o, out key, out alpha, out f) && f == 2 && alpha > 0 && alpha < 255) ShowWindowAsync(o, 0);
            return true;
        }, IntPtr.Zero);
    }
    // One without a title bar, like the picture a program shows while it loads, can't be dragged in Windows at all, and the program may be too
    // busy to notice. But it's a window of its own on the desktop there, so that's asked to move it, unless there's something to press.
    // This has a thread to itself and asks for the window itself: what else is done here can be kept waiting by a busy program. If the
    // desktop has another one there, it leaves it alone.
    [DllImport("user32")] static extern IntPtr WindowFromPoint(Point p);
    static bool Bare(IntPtr w) {
        int style = GetWindowLong(w, -16), ex = GetWindowLong(w, -20);
        // Without a title bar, not to be resized, and not one FreeRDP shows like a menu (see Rise).
        return w != IntPtr.Zero && IsWindowVisible(w) && (style & 0xC00000) != 0xC00000 && (style & 0x50000) == 0 && (style >= 0 || (style & 0x80000) != 0) && (ex & 0x8000080) == 0 && Array.IndexOf(light, Class(w)) < 0;
    }
    static void Drags() {
        bool was = false, may = false; Point from = new Point(), p; IntPtr w = IntPtr.Zero, at = IntPtr.Zero;
        for (;; System.Threading.Thread.Sleep(may ? 15 : 30)) try {
            bool down = GetAsyncKeyState(1) < 0; if (!down || !GetCursorPos(out p)) { was = down; may = false; continue; }
            if (!was) { was = true; from = p; at = WindowFromPoint(p); w = GetAncestor(at, 2); may = Bare(w) && (at == w || Class(at) == "Static"); continue; }
            if (!may || Math.Abs(p.X - from.X) + Math.Abs(p.Y - from.Y) < 6) continue;
            may = false; int pid; var i = new Input(); i.Size = Marshal.SizeOf(i);
            if (GetGUIThreadInfo(GetWindowThreadProcessId(at, out pid), ref i) && (i.Capture != IntPtr.Zero || (i.Flags & 2) != 0)) continue;
            Log("window " + w + " dragged by an empty part"); File.WriteAllText(Path.Combine(dir, "drag"), w.ToInt64() + " " + DateTime.UtcNow.Ticks + "\n");
        } catch (Exception e) { Log("" + e); }
    }
    static IntPtr pulled; static Point pulledFrom, stood; static int pulls;
    static IntPtr Both(Point p) { return new IntPtr((p.Y << 16) | (p.X & 0xFFFF)); }
    static void Pulled(IntPtr w, Point was) {
        Point p; int pid; if (GetAsyncKeyState(1) >= 0) { pulled = IntPtr.Zero; return; }
        if (over != w || IsZoomed(w) || !GetCursorPos(out p)) return;
        if (pulled != w) { pulled = w; pulledFrom = p; pulls = 0; stood = was; }
        if (pulls < 0 || ++pulls < 2 || Math.Abs(p.X - pulledFrom.X) + Math.Abs(p.Y - pulledFrom.Y) < 3) return;
        var i = new Input(); i.Size = Marshal.SizeOf(i);      // 2: Windows is moving it already
        if (!GetGUIThreadInfo(GetWindowThreadProcessId(w, out pid), ref i) || (i.Flags & 2) != 0 || i.Capture == IntPtr.Zero || GetAncestor(i.Capture, 2) != w) return;
        pulls = -1; Point there = p; ScreenToClient(i.Capture, ref there); Log("window " + w + " handed over while dragged");
        var s = Size(w); if (s.Heard != DateTime.MinValue) { s.Off = new Point { X = stood.X - s.There.L, Y = stood.Y - s.There.T }; s.Return = true; }
        // The program does that when it's ready to, so not in here.
        var t = new System.Threading.Thread((System.Threading.ThreadStart)delegate {
            bool docks = Docks(w); if (docks) { PostMessage(i.Capture, 0x100, new IntPtr(27), new IntPtr(0x10001)); PostMessage(i.Capture, 0x101, new IntPtr(27), new IntPtr(0xC0010001L)); }
            for (int n = 0; docks && n < 20; n++) { System.Threading.Thread.Sleep(20); docks = GetGUIThreadInfo(GetWindowThreadProcessId(w, out pid), ref i) && i.Capture != IntPtr.Zero; if (!docks) { i.Capture = IntPtr.Zero; Tidy(w); } }
            if (i.Capture != IntPtr.Zero) PostMessage(i.Capture, 0x202, IntPtr.Zero, Both(there));
            if (GetAsyncKeyState(1) < 0) PostMessage(w, 0x112, new IntPtr(0xF012), Both(p));
        }); t.IsBackground = true; t.Start();
    }
    static void Moved(IntPtr hook, uint ev, IntPtr w, int obj, int child, uint thread, uint time) { if (obj == 0) lock (gate) Moved(w); }
    // It can be a pixel off, as sizes get rounded. After a small move that could be the program's own doing.
    static bool Times(int x, int dx, int y, int dy) { int off = Math.Abs(dx) + Math.Abs(dy) >= 30 ? 2 : 0; for (int i = 1; i < 5; i++) if (Math.Abs(x - i * dx) <= off && Math.Abs(y - i * dy) <= off) return true; return false; }
    static void Moved(IntPtr w) {
        Place was; if (!places.TryGetValue(w, out was)) return;
        Place now = Look(w); int dx = now.At.X - was.At.X, dy = now.At.Y - was.At.Y, n = 0;
        if (dx != 0 || dy != 0) foreach (var k in was.In) {
            Point at; if (now.In.TryGetValue(k.Key, out at) && Times(at.X - k.Value.X, dx, at.Y - k.Value.Y, dy)) { SetWindowPos(k.Key, IntPtr.Zero, k.Value.X, k.Value.Y, 0, 0, 0x15); now.In[k.Key] = k.Value; n++; }
        }
        if (n > 0) { RedrawWindow(w, IntPtr.Zero, IntPtr.Zero, 0x485); }
        if (dx != 0 || dy != 0) Log("window " + w + " moved " + dx + "," + dy + ", put back " + n + " of " + was.In.Count);
        if ((dx != 0 || dy != 0) && now.W == was.W && now.H == was.H) Pulled(w, was.At);
        if (Slides(w, dx, dy, was, now)) { now = Look(w); now.Placed = true; places[w] = now; again[w] = DateTime.UtcNow; return; }
        now.Placed = was.Placed || dx != 0 || dy != 0;
        if (dx != 0 || dy != 0 || now.W != was.W || now.H != was.H) again[w] = DateTime.UtcNow;
        // And it leaves the invisible frame out, on the left, on the right and below. A window gets it back when it's first placed, and one that can't be resized always, unless the desktop insists.
        now.Again = was.Again; now.Last = was.Last; if ((DateTime.UtcNow - now.Last).TotalSeconds > 2) now.Again = 0; int less = was.W - now.W;
        if (less > 0 && less <= 80 && was.H - now.H <= 80 && was.H - now.H >= -3 && ((GetWindowLong(w, -16) & 0x40000) == 0 || !was.Placed) && now.Again < 3 && !Near(Size(w).Mine, now.W, now.H)) {
            now.Again++; now.Last = DateTime.UtcNow; { Rect at; GetWindowRect(w, out at); SetWindowPos(w, IntPtr.Zero, at.L - less / 2, at.T, was.W, was.H, 0x34); now.At.X -= less / 2; } again[w] = DateTime.UtcNow; Log("window " + w + " back to " + was.W + "x" + was.H + " from " + now.W + "x" + now.H); now.W = was.W; now.H = was.H;
        }
        places[w] = now; Resized(w, was, now); Size(w).Moved = DateTime.UtcNow;
    }
    [DllImport("user32")] static extern bool GetClientRect(IntPtr w, out Rect r);
    [DllImport("user32")] static extern int GetWindowLong(IntPtr w, int what);

    static void Seen(IntPtr hook, uint ev, IntPtr w, int obj, int child, uint thread, uint time) {
        if (obj == 0 && w != IntPtr.Zero && GetAncestor(w, 2) == w && !Blank(w)) { lock (gate) { Seen(w); if ((GetWindowLong(w, -16) & 0xC00000) == 0xC00000) rising[w] = DateTime.UtcNow; } if ((GetWindowLong(w, -16) & 0xC00000) == 0xC00000) Over(over); }
    }
    static void Seen(IntPtr w) {
        if (!places.ContainsKey(w)) { var p = places[w] = Look(w); var s = Size(w); s.Taken = new Point { X = p.W, Y = p.H }; s.Took = DateTime.UtcNow; }
        // FreeRDP doesn't put a window on the screen that goes from hidden to maximized. It does with a normal one.
        if (IsZoomed(w) && !maximize.ContainsKey(w)) { maximize[w] = DateTime.UtcNow; ShowWindowAsync(w, 9); Log("maximized window of " + Pid(w)); }
        if (Class(w) != "ConsoleWindowClass") return;
        Con c; int pid = Pid(w);
        if (consoles.TryGetValue(w, out c)) { return; }
        consoles[w] = c = new Con { Since = DateTime.UtcNow };
        if (opening > 0 || asked.Contains(pid)) { c.Settled = true; Log("console " + pid + " was asked for"); return; }
        ShowWindow(w, 0); Log("console " + pid + " put away");
    }

    [DllImport("user32")] static extern bool IsZoomed(IntPtr w);
    [DllImport("user32")] static extern IntPtr GetAncestor(IntPtr w, uint what);
    [DllImport("user32")] static extern bool ShowWindowAsync(IntPtr w, int how);
    static Dictionary<IntPtr, DateTime> maximize = new Dictionary<IntPtr, DateTime>();
    // The desktop and Windows can each give a window a size at the same time, and end up with the one the other just left.
    // The one on the screen counts. Asked once: Windows needn't be able to, and then the desktop hears of the size it did get.
    [DllImport("dwmapi")] static extern int DwmGetWindowAttribute(IntPtr w, int what, out Rect r, int size);
    static Dictionary<IntPtr, long> fitted = new Dictionary<IntPtr, long>();
    static void Fit(IntPtr w, int width, int height) {
        Rect r, seen; if (IsZoomed(w) || (GetWindowLong(w, -16) & 0x40000) == 0 || !GetWindowRect(w, out r) || DwmGetWindowAttribute(w, 9, out seen, 16) != 0) return;
        int dw = width - (seen.R - seen.L), dh = height - (seen.B - seen.T); if (dw == 0 && dh == 0) { fitted.Remove(w); return; }
        // Unless that's one it just had: then the desktop did give it this one, and FreeRDP took it back.
        lock (gate) { var s = Size(w); int x = r.R - r.L, y = r.B - r.T; if (s.Due != DateTime.MinValue) return;
            if (s.Again < 3 && (DateTime.UtcNow - s.Changed).TotalSeconds < 3 && Near(s.Taken, x + dw, y + dh)) { s.Again++; s.Want = new Point { X = x, Y = y }; s.Nudge = true; s.Due = s.Changed.AddMilliseconds(1100); return; } }
        long size = ((long)width << 32) | (uint)height, had; if (fitted.TryGetValue(w, out had) && had == size) return;
        fitted[w] = size; Log("window " + w + " fitted to " + width + "x" + height + " from " + (width - dw) + "x" + (height - dh)); SetWindowPos(w, IntPtr.Zero, 0, 0, r.R - r.L + dw, r.B - r.T + dh, 0x4016);
    }
    static Dictionary<IntPtr, DateTime> again = new Dictionary<IntPtr, DateTime>();      // to be told their frame changed, once they've settled: it stays black otherwise
    [DllImport("user32")] static extern bool PostMessage(IntPtr w, uint m, IntPtr a, IntPtr b);
    static void Frame(IntPtr w) { SetWindowPos(w, IntPtr.Zero, 0, 0, 0, 0, 0x4037); PostMessage(w, 0x31F, new IntPtr(1), IntPtr.Zero); RedrawWindow(w, IntPtr.Zero, IntPtr.Zero, 0x485); }
    static void Maximize() {
        lock (gate) foreach (var k in again.ToList()) if ((DateTime.UtcNow - k.Value).TotalMilliseconds > 300) { Frame(k.Key); again.Remove(k.Key); }
        lock (gate) foreach (var k in maximize.ToList()) if ((DateTime.UtcNow - k.Value).TotalMilliseconds > 700) { if (IsWindow(k.Key)) ShowWindowAsync(k.Key, 3); maximize.Remove(k.Key); }
    }

    // FreeRDP shows a window without a title bar that's marked as a tool window, or has no system menu, like a menu: it can't be moved,
    // the keyboard doesn't go there, and clicks land beside it once the desktop moves it. Programs do that with sign-in and set-up windows too.
    // Those come to the front, which menus, lists and tips don't, so then they get to be a window like others. (The Linux side shows them anew.)
    static readonly string[] light = { "#32768", "#32769", "#32771", "tooltips_class32", "ComboLBox", "SysShadow" };
    static readonly Dictionary<IntPtr, DateTime> rising = new Dictionary<IntPtr, DateTime>();
    [DllImport("user32")] static extern uint GetDpiForSystem();
    static void Rise() {
        List<IntPtr> due; if (GetAsyncKeyState(1) < 0) return;      // not in the middle of a click or while it's dragged
        lock (gate) { due = rising.Where(k => (DateTime.UtcNow - k.Value).TotalMilliseconds > 100 && Calm(k.Key, k.Value)).Select(k => k.Key).ToList(); foreach (var w in due) rising.Remove(w); }
        // A program that's busy lets us wait, so each on a thread of its own.
        foreach (var one in due) { var w = one; if (Menulike(w)) { var t = new System.Threading.Thread((System.Threading.ThreadStart)delegate { try { Rise(w); } catch (Exception e) { Log("" + e); } }); t.IsBackground = true; t.Start(); } }
    }
    // Programs size a window a few times as they open it. What it has once that's over is what it's to keep: becoming one like others
    // moves it, and there are some (Autodesk's) that then make themselves larger by the scale of the screen once more.
    static bool Calm(IntPtr w, DateTime since) {
        Sizes s; var now = DateTime.UtcNow; if (!sizes.TryGetValue(w, out s) || (now - since).TotalSeconds > 3) return true;
        return (now - (s.Changed > s.Born ? s.Changed : s.Born)).TotalMilliseconds > 400;
    }
    static bool Menulike(IntPtr w) {
        int style = GetWindowLong(w, -16), ex = GetWindowLong(w, -20); bool titled = (style & 0xC00000) == 0xC00000, plain = style < 0 && (style & 0x80000) == 0; Rect r;
        if (!IsWindowVisible(w) || GetAncestor(w, 2) != w || (ex & 0x8000000) != 0 || (ex & 0x80) == 0 && !plain || Array.IndexOf(light, Class(w)) >= 0 || !GetWindowRect(w, out r)) return false;
        int pid = Pid(w), dpi = (int)GetDpiForSystem(), width = (r.R - r.L) * 96 / dpi, height = (r.B - r.T) * 96 / dpi; if (pid == me || width < 40 || height < 40) return false;
        try { using (var p = Process.GetProcessById(pid)) if (system.Contains(p.ProcessName)) return false; } catch { return false; }
        if (titled) return true;
        // A list or a choice of colours may come to the front as well. It belongs to a window that can still be used, and it's small.
        IntPtr of = GetWindow(w, 4); return GetForegroundWindow() == w && (of == IntPtr.Zero || !IsWindowEnabled(of) || Pid(of) != pid || width >= 480 && height >= 320);
    }
    static void Rise(IntPtr w) {
        int style = GetWindowLong(w, -16), ex = GetWindowLong(w, -20); Rect a, b, r; bool titled = (style & 0xC00000) == 0xC00000; GetClientRect(w, out a);
        lock (gate) { int was; if (through.TryGetValue(w, out was)) through[w] = was & ~0x80; if ((!titled || Docks(w)) && GetWindowRect(w, out r)) { var s = Size(w); s.Keep = new Point { X = r.R - r.L, Y = r.B - r.T }; s.Until = DateTime.UtcNow.AddMilliseconds(1500); } }
        if ((ex & 0x80) != 0) SetWindowLong(w, -20, ex & ~0x80);
        // With a title bar it'd get a close button that way.
        if (style < 0 && (style & 0x80000) == 0) SetWindowLong(w, -16, titled ? style & 0x7FFFFFFF : style | 0x80000);
        SetWindowPos(w, IntPtr.Zero, 0, 0, 0, 0, 0x37); GetClientRect(w, out b);
        if ((a.R != b.R || a.B != b.B) && GetWindowRect(w, out r)) SetWindowPos(w, IntPtr.Zero, 0, 0, r.R - r.L + a.R - b.R, r.B - r.T + a.B - b.B, 0x16);
        Log("window " + w + " made one like others");
    }

    // Of sizes that follow each other within a second FreeRDP only takes the first, and may then give the window that one back.
    // So what it takes is kept track of here. A window that gets that one back has the size from before again, when FreeRDP listens.
    class Sizes { public Point Mine, Want, Taken, Keep; public DateTime Until, Due, Changed, Moved, Heard, Took; public Rect There; public DateTime Born = DateTime.UtcNow; public int Again, Tries; public bool Fixed; public bool Nudge; public Point Off; public bool Return; }
    static readonly Dictionary<IntPtr, Sizes> sizes = new Dictionary<IntPtr, Sizes>();
    static bool Near(Point p, int x, int y) { return Math.Abs(p.X - x) <= 3 && Math.Abs(p.Y - y) <= 3; }
    // Larger by the scale of the screen: a program or Windows taking it into account once too often, or about to take that back.
    static bool Scaled(Point p, int x, int y) { int dpi = (int)GetDpiForSystem(); return dpi != 96 && Math.Abs(p.X * dpi / 96 - x) <= 8 && Math.Abs(p.Y * dpi / 96 - y) <= 8; }
    // With a title bar there's a frame FreeRDP doesn't know of, and that's seen to above.
    static int Slack(IntPtr w) { return (GetWindowLong(w, -16) & 0xC00000) == 0xC00000 ? 80 : 3; }
    static Sizes Size(IntPtr w) { Sizes s; if (!sizes.TryGetValue(w, out s)) sizes[w] = s = new Sizes(); return s; }
    static void Resized(IntPtr w, Place was, Place now) {
        if (was.W == now.W && was.H == now.H || IsZoomed(w)) return;
        var s = Size(w); DateTime before = s.Changed, t = s.Changed = DateTime.UtcNow; bool back = Near(s.Taken, now.W, now.H) && !Near(s.Taken, was.W, was.H);
        if ((t - s.Took).TotalMilliseconds >= 1000) { s.Took = t; s.Taken = new Point { X = now.W, Y = now.H }; }
        if (Near(s.Mine, now.W, now.H) || Math.Max(Math.Abs(was.W - now.W), Math.Abs(was.H - now.H)) <= Slack(w)) return;
        if (t < s.Until && (Scaled(s.Keep, now.W, now.H) || Scaled(s.Taken, now.W, now.H))) { s.Want = s.Keep; s.Nudge = false; s.Due = s.Took.AddMilliseconds(1100); return; }
        // One that can be resized may go back because somebody does just that. Not while it opens, though, and that fast.
        if ((GetWindowLong(w, -16) & 0x40000) != 0 && (s.Fixed || (t - s.Born).TotalSeconds > 4 || (t - before).TotalMilliseconds > 700)) back = false;
        s.Due = DateTime.MinValue; if (!back || Scaled(new Point { X = now.W, Y = now.H }, was.W, was.H) || s.Again >= 3 || was.W < 32 || was.H < 32) return;
        s.Again++; s.Want = new Point { X = was.W, Y = was.H }; s.Nudge = false; s.Due = t.AddMilliseconds(1200);
    }
    // Where the desktop there has it, and in what size. A program may move or size its own window and the desktop not follow. FreeRDP
    // doesn't hear of that, and then each click lands beside it. For the place, the desktop counts, and for the size the program, if it's fixed.
    static void Told(IntPtr w, int width, int height, int x, int y) { var s = Size(w); s.There = new Rect { L = x, T = y, R = x + width, B = y + height }; s.Heard = DateTime.UtcNow; s.Tries = 0; }
    static void Settle(IntPtr w, Sizes s) {
        var now = DateTime.UtcNow; Rect r, seen; int slack = Slack(w); double still = Math.Min((now - s.Moved).TotalMilliseconds, (now - s.Heard).TotalMilliseconds);
        if (s.Heard == DateTime.MinValue || still < 400 || !IsWindowVisible(w) || IsZoomed(w) || IsIconic(w) || GetAsyncKeyState(1) < 0 || !GetWindowRect(w, out r)) return;
        if (s.Return) {      // after a drag it's to be where it was before, seen from where the desktop has it
            s.Return = false; if (Docks(w)) Tidy(w); Point at = new Point(); ClientToScreen(w, ref at); int x0 = s.There.L + s.Off.X - at.X, y0 = s.There.T + s.Off.Y - at.Y;
            if (x0 != 0 || y0 != 0) { s.Moved = now; Log("window " + w + " " + x0 + "," + y0 + " further after the drag"); SetWindowPos(w, IntPtr.Zero, r.L + x0, r.T + y0, 0, 0, 0x4015); return; }
        }
        if (DwmGetWindowAttribute(w, 9, out seen, 16) != 0 || seen.R <= seen.L) seen = r;
        if ((Math.Abs(seen.L - s.There.L) > slack || Math.Abs(seen.T - s.There.T) > slack) && s.Tries < 3) {
            s.Tries++; s.Moved = now; Log("window " + w + " back to " + s.There.L + "," + s.There.T + " from " + seen.L + "," + seen.T);
            SetWindowPos(w, IntPtr.Zero, s.There.L - seen.L + r.L, s.There.T - seen.T + r.T, 0, 0, 0x4015); return;
        }
        int width = s.There.R - s.There.L, height = s.There.B - s.There.T, x = r.R - r.L, y = r.B - r.T;
        if ((now - s.Changed).TotalMilliseconds < 1200 || (GetWindowLong(w, -16) & 0x40000) != 0 || s.Due != DateTime.MinValue || s.Again >= 3 || Math.Max(Math.Abs(x - width), Math.Abs(y - height)) <= slack) return;
        s.Again++; s.Want = new Point { X = x, Y = y }; s.Nudge = true; s.Due = now;
    }
    [DllImport("user32")] static extern bool IsIconic(IntPtr w);
    static void Resize() {
        if (GetAsyncKeyState(1) >= 0) pulled = IntPtr.Zero;
        lock (gate) foreach (var k in sizes.ToList()) {
            var s = k.Value; if (!IsWindow(k.Key)) { sizes.Remove(k.Key); continue; }
            Settle(k.Key, s);
            if (s.Due == DateTime.MinValue || s.Due > DateTime.UtcNow || !IsWindowVisible(k.Key)) continue;
            s.Mine = new Point { X = s.Want.X + (s.Nudge ? 4 : 0), Y = s.Want.Y }; s.Due = s.Nudge ? DateTime.UtcNow.AddMilliseconds(1200) : DateTime.MinValue; s.Nudge = false;
            Log("window " + k.Key + " to have " + s.Mine.X + "x" + s.Mine.Y); SetWindowPos(k.Key, IntPtr.Zero, 0, 0, s.Mine.X, s.Mine.Y, 0x4016);
        }
    }

    static void Consoles() {
        List<KeyValuePair<IntPtr, Con>> all; lock (gate) all = consoles.ToList();
        foreach (var k in all) {
            if (!IsWindow(k.Key)) { lock (gate) consoles.Remove(k.Key); continue; }
            if (k.Value.Settled || (DateTime.UtcNow - k.Value.Since).TotalSeconds < 2) continue;
            k.Value.Since = DateTime.UtcNow;
            using (var p = Process.Start(new ProcessStartInfo(Application.ExecutablePath, "--says " + Pid(k.Key)) { UseShellExecute = false }))
                if (p.WaitForExit(1500) && p.ExitCode == 1 && IsWindow(k.Key)) { k.Value.Settled = true; ShowWindow(k.Key, 5); SetForegroundWindow(k.Key); Log("console " + Pid(k.Key) + " has something to say"); }
        }
    }

    // A click goes to the window that's on top here, so that has to be the one the pointer is over there.
    [DllImport("user32")] static extern bool SystemParametersInfo(uint a, uint b, IntPtr c, uint f);
    [DllImport("user32")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32")] static extern IntPtr GetLastActivePopup(IntPtr w);
    [DllImport("user32")] static extern bool IsWindowEnabled(IntPtr w);
    [DllImport("user32")] static extern int SetWindowLong(IntPtr w, int what, int to);
    [DllImport("user32")] static extern bool SetLayeredWindowAttributes(IntPtr w, uint key, byte alpha, uint f);
    [DllImport("user32")] static extern bool AttachThreadInput(uint a, uint b, bool on);
    [DllImport("kernel32")] static extern uint GetCurrentThreadId();
    static System.Threading.AutoResetEvent wake = new System.Threading.AutoResetEvent(false); static object gate = new object();   // over what both threads use
    static FileSystemWatcher news; static Control ui; static Dictionary<IntPtr, int> through = new Dictionary<IntPtr, int>();
    // Windows may not see a folder yet that was only just made. Requests get looked for every 200 ms in any case.
    static void Watch() {
        if (news != null) return;
        var n = new FileSystemWatcher(Path.Combine(dir, "in")) { NotifyFilter = NotifyFilters.FileName };
        FileSystemEventHandler on = delegate(object o, FileSystemEventArgs e) { ui.BeginInvoke((Action)delegate { try { News(e.Name); } catch (Exception x) { Log("" + x); } }); };
        n.Created += on; n.Renamed += delegate(object o, RenamedEventArgs e) { on(o, e); };
        n.Error += delegate(object o, ErrorEventArgs e) { Log("watching: " + e.GetException().Message); news = null; n.Dispose(); };
        try { n.EnableRaisingEvents = true; news = n; } catch (Exception e) { Log("watching: " + e.Message); n.Dispose(); }
    }
    static void News(string name) {
        if (name == null) return; string[] p = name.Split('-');
        if (p[0] == "over" || p[0] == "focus" || p[0] == "size") { var w = new IntPtr(int.Parse(p[1])); if (IsWindow(w)) { if (p[0] == "size") { Fit(w, int.Parse(p[4]), int.Parse(p[5])); lock (gate) Told(w, int.Parse(p[4]), int.Parse(p[5]), int.Parse(p[6].Replace('n', '-')), int.Parse(p[7].Replace('n', '-'))); } else if (p[0] == "over") Over(w); else if (w == over) Later(w); else Focus(w); } try { File.Delete(Path.Combine(dir, "in", name)); } catch { } }
        else if (name[0] != '.') wake.Set();
    }
    static bool Owns(IntPtr w, IntPtr of) { for (int i = 0; i < 9 && of != IntPtr.Zero; i++) { of = GetWindow(of, 4); if (of == w) return true; } return false; }
    // What's above it goes behind it. Always-on-top windows and those it owns can't, so a click passes through them instead.
    // (Lifting it over them would do too, but the desktop there would put it on top as well.)
    static IntPtr over; static EventProc front;      // looked at again when something shows or comes to the front: the pointer needn't have moved
    static void Over(IntPtr w) {
        over = w; if (!IsWindow(w)) return;
        var above = new List<IntPtr>(); bool past = false; var pass = new HashSet<IntPtr>();
        EnumWindows(delegate(IntPtr o, IntPtr l) {
            if (o == w) past = true;
            else if (!past && IsWindowVisible(o) && ((GetWindowLong(o, -16) & 0xC00000) == 0xC00000 || Bare(o))) { if ((GetWindowLong(o, -20) & 8) != 0 || Owns(w, o)) pass.Add(o); else above.Add(o); }
            return true;
        }, IntPtr.Zero);
        above.Reverse(); foreach (var o in above) SetWindowPos(o, w, 0, 0, 0, 0, 0x4213);
        foreach (var o in through.Keys.Where(o => !pass.Contains(o)).ToList()) { if (IsWindow(o)) { SetWindowLong(o, -20, through[o]); Frame(o); } through.Remove(o); }
        foreach (var o in pass) if (!through.ContainsKey(o)) { int was = GetWindowLong(o, -20); through[o] = was; SetWindowLong(o, -20, was | 0x80020); if ((was & 0x80000) == 0) SetLayeredWindowAttributes(o, 0, 255, 2); Frame(o); }
    }
    // With the pointer over it, it was most likely clicked. That brings it to the front by itself, and doing it as well would undo the click.
    [DllImport("user32")] static extern short GetAsyncKeyState(int key);
    static void Later(IntPtr w) {
        var t = new Timer { Interval = 120 };
        t.Tick += delegate { if (GetAsyncKeyState(1) < 0 || GetAsyncKeyState(2) < 0) return; t.Dispose(); if (IsWindow(w)) Focus(w); }; t.Start();
    }
    static void Focus(IntPtr w) {
        IntPtr was = GetForegroundWindow(), to = IsWindowEnabled(w) ? w : GetLastActivePopup(w);
        if (was == to) return;
        uint mine = GetCurrentThreadId(); int pid; uint theirs = GetWindowThreadProcessId(was, out pid);
        bool ok = SetForegroundWindow(to); if (!ok || GetForegroundWindow() != to) { AttachThreadInput(mine, theirs, true); ok = SetForegroundWindow(to); AttachThreadInput(mine, theirs, false); }
        Log("front " + to + (GetForegroundWindow() == to ? "" : " refused"));
    }

    // Each request is a file with a name of its own: what Windows has read of one before, it keeps for a while.
    static void Requests() {
        foreach (var f in Directory.GetFiles(Path.Combine(dir, "in"))) {
            string id = Path.GetFileName(f); if (id.StartsWith("over-") || id.StartsWith("focus-") || id.StartsWith("size-")) { News(id); continue; }
            if (id[0] == '.' || requests.ContainsKey(id)) continue;
            string path = File.ReadAllText(f, Encoding.UTF8).TrimEnd('\r', '\n'); File.Delete(f); Open(id, path);
        }
    }

    static void Open(string id, string path) {
        bool script = path.StartsWith("!run "); lock (gate) requests[id] = new Request { Id = id, Script = script }; if (!script) last = id; busy = DateTime.UtcNow; Log("open " + id + " " + path);
        if (path == "!logoff") { Say(id, "closed"); SignOut(); return; }
        var t = new System.Threading.Thread((System.Threading.ThreadStart)delegate { Start(id, path); }); t.SetApartmentState(System.Threading.ApartmentState.STA); t.IsBackground = true; t.Start();
    }
    static void Start(string id, string path) {
        bool script = path.StartsWith("!run "), console = !script && IsConsole(path); if (console) System.Threading.Interlocked.Increment(ref opening);      // its window can show before Start is back
        try {
            var p = script
                ? Process.Start(new ProcessStartInfo("conhost.exe", "--headless powershell -NoProfile -ExecutionPolicy Bypass -File \"" + Path.Combine(dir, path.Substring(5)) + "\"") { UseShellExecute = false })
                : Process.Start(new ProcessStartInfo(path) { UseShellExecute = true, WorkingDirectory = path.StartsWith(@"\\") ? @"C:\Users\Public" : Path.GetDirectoryName(path) });
            if (p != null) lock (gate) { owner[p.Id] = id; if (console) asked.Add(p.Id); }
            lock (gate) { requests[id].Up = true; requests[id].Quiet = DateTime.UtcNow; if (!requests[id].Shown) Say(id, "started"); }
        } catch (Exception e) { lock (gate) requests[id].Done = true; Say(id, "error " + e.Message); } finally { if (console) System.Threading.Interlocked.Decrement(ref opening); }
    }
    static bool IsConsole(string path) {
        string x = Path.GetExtension(path).ToLowerInvariant(); if (x == ".bat" || x == ".cmd" || x == ".ps1") return true; if (x != ".exe") return false;
        try { using (var r = new BinaryReader(File.OpenRead(path))) { r.BaseStream.Position = 0x3c; int pe = r.ReadInt32(); r.BaseStream.Position = pe + 0x5c; return r.ReadUInt16() == 3; } } catch { return false; }
    }

    static readonly HashSet<string> system = new HashSet<string>(StringComparer.OrdinalIgnoreCase) { "rdpshell", "rdpinit", "ShellHost", "ShellExperienceHost", "SearchHost", "StartMenuExperienceHost", "sihost", "TextInputHost", "explorer", "LogonUI", "dwm", "CrossDeviceResume", "ctfmon" };
    static List<int> Windows() {
        var found = new List<int>();
        EnumWindows(delegate(IntPtr w, IntPtr l) {
            Rect r; int cloaked = 0, pid = Pid(w);
            if (pid == me || !IsWindowVisible(w) || !GetWindowRect(w, out r) || r.R - r.L < 2 || r.B - r.T < 2) return true;
            DwmGetWindowAttribute(w, 14, out cloaked, 4); if (cloaked != 0) return true;
            try { using (var p = Process.GetProcessById(pid)) if (system.Contains(p.ProcessName)) return true; } catch { return true; }
            found.Add(pid); return true;
        }, IntPtr.Zero);
        return found;
    }

    static DateTime read = DateTime.UtcNow;
    static void SignOut() { Log("signing out"); File.Delete(Path.Combine(dir, "alive")); WTSLogoffSession(IntPtr.Zero, session, false); }

    // Windows' own marker for a connection like this, and what notices a finger at the edge of a touch screen.
    // Neither has anything to see in it there, and both are a blank window here.
    static readonly string[] blank = { "TsWindow_GeneralWindowClass", "EdgeUiInputWndClass", "EdgeUiInputTopWndClass" };
    static bool Blank(IntPtr w) { string c = Class(w); if (Array.IndexOf(blank, c) < 0) return false; ShowWindowAsync(w, 0); Log("put away " + c); return true; }
    [DllImport("user32", CharSet = CharSet.Unicode)] static extern IntPtr FindWindow(string cls, string title);
    static void Tick() {
        // Not while requests can't be read: a new connection is better then.
        if ((DateTime.UtcNow - beat).TotalSeconds >= 5 && (DateTime.UtcNow - read).TotalSeconds < 10) { beat = DateTime.UtcNow; File.WriteAllText(Path.Combine(dir, "alive"), session + "\n"); }
        Watch(); try { Requests(); read = DateTime.UtcNow; } catch (IOException x) { Log("requests: " + x.Message); } Consoles(); Maximize(); Rise(); Resize();
        foreach (string c in blank) { IntPtr w = FindWindow(c, null); if (w != IntPtr.Zero && IsWindowVisible(w)) Blank(w); }
        // A new process belongs to what its parent belongs to.
        var live = new HashSet<int>(); IntPtr snap = CreateToolhelp32Snapshot(2, 0); var e = new Entry { Size = (uint)Marshal.SizeOf(typeof(Entry)) };
        lock (gate) for (bool ok = Process32FirstW(snap, ref e); ok; ok = Process32NextW(snap, ref e)) { live.Add(e.Pid); string o; if (!owner.ContainsKey(e.Pid) && owner.TryGetValue(e.Parent, out o)) owner[e.Pid] = o; }
        CloseHandle(snap); var now = DateTime.UtcNow; var windows = Windows();
        lock (gate) {
        foreach (var w in places.Keys.Where(w => !IsWindow(w)).ToList()) places.Remove(w);
        foreach (var p in owner.Keys.Where(p => !live.Contains(p)).ToList()) { owner.Remove(p); asked.Remove(p); }
        foreach (int p in windows) { if (!owner.ContainsKey(p) && last != null) owner[p] = last; Request r; if (owner.ContainsKey(p) && requests.TryGetValue(owner[p], out r)) { r.Quiet = now; if (!r.Shown) { r.Shown = true; Say(r.Id, "shown"); Log("shown " + r.Id); } } }
        foreach (var r in requests.Values) if (!r.Done && r.Up) {
            bool runs = owner.ContainsValue(r.Id); if (r.Script && runs) busy = now; double quiet = (now - r.Quiet).TotalSeconds;
            if (r.Script ? !runs : r.Shown ? quiet > (runs ? 5 : 1.5) : !runs && quiet > 10) { r.Done = true; Say(r.Id, "closed"); Log("closed " + r.Id); }
        }
        }
        if (windows.Count > 0) busy = now;
        if ((now - busy).TotalMinutes > 10) SignOut();
    }
}
