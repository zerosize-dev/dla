using System;
using System.IO;
using System.IO.Pipes;
using System.Net.Sockets;
using System.Text;
using System.Threading;

namespace DlaAgent
{
    /// <summary>
    /// The request for a heap dump that this process sends to its own runtime. It is the message
    /// that `dotnet-dump collect --type Heap` sends, written by hand so that the agent needs no
    /// package: the runtime's diagnostics server receives it and writes the dump with its own
    /// createdump child (on Linux the runtime lets that child attach, which a child started by the
    /// agent itself is not always allowed to do, e.g. under Yama ptrace_scope=1).
    ///
    /// Byte layout, checked against the public source of dotnet/diagnostics (branch main, read in
    /// December 2026): src/Microsoft.Diagnostics.NETCore.Client DiagnosticsIpc/IpcHeader.cs,
    /// IpcMessage.cs, IpcCommands.cs, IpcTransport.cs (endpoint names), DiagnosticsClient.cs
    /// (WriteDump, CreateWriteDumpMessage, ValidateResponseMessage), BinaryWriterExtensions.cs
    /// (WriteString) and documentation/design-docs/ipc-protocol.md; and by running it against runtime
    /// 8 and 10 (the tests of this project).
    ///
    ///  - header, 20 bytes: "DOTNET_IPC_V1" and a zero byte (14 bytes), total message size as uint16,
    ///    command set (1 = dump), command id, uint16 zero;
    ///  - command id 3 (GenerateCoreDump3) and 2 (GenerateCoreDump2) take: the path as a string (int32
    ///    count of UTF-16 chars including the final zero, then the chars), the dump type as uint32 (2 =
    ///    WithHeap), flags as uint32 (0);
    ///  - command id 1 (GenerateCoreDump, oldest runtimes) takes the path, the dump type and a
    ///    logging flag as uint32;
    ///  - the answer is a header whose command id is 0 (OK) or 255 (error; the payload starts with the
    ///    HRESULT as uint32). The answer comes after the dump is written. Unknown command is
    ///    0x80131385: the next older command id is tried.
    ///  - endpoint: Unix, the socket file `dotnet-diagnostic-&lt;pid&gt;-&lt;key&gt;-socket` in the temp
    ///    directory of the process; Windows, the named pipe `dotnet-diagnostic-&lt;pid&gt;`.
    /// </summary>
    internal static class DiagIpc
    {
        private const int HeaderSize = 20;
        private const uint UnknownCommand = 0x80131385;
        private const uint DumpTypeWithHeap = 2;
        private static readonly object Mu = new object();
        private static IDisposable? open;
        private static Stream? pre;

        /// <summary>Closes the connection in use, so that a thread waiting for the answer is released.</summary>
        internal static void Abort()
        {
            IDisposable? o;
            lock (Mu)
            {
                o = open;
                open = null;
            }
            try
            {
                o?.Dispose();
            }
            catch (Exception)
            {
                // Already closed.
            }
        }

        /// <summary>
        /// Asks the runtime of this process to write a heap dump to <paramref name="path"/> and waits
        /// for its answer. Returns null when the dump was written, else the reason it was not.
        /// <paramref name="sentMs"/> is the agent time at which the request was sent: the heap is
        /// frozen a few milliseconds later.
        /// </summary>
        internal static string? WriteHeapDump(string path, out double sentMs, out double requestedMs)
        {
            sentMs = Dump.ElapsedMs;
            requestedMs = sentMs;
            try
            {
                string pathToUse = OperatingSystem.IsWindows() ? "\"" + path + "\"" : path;
                int[] ids = { 3, 2, 1 };
                foreach (int id in ids)
                {
                    Stream? s;
                    string? why = null;
                    lock (Mu)
                    {
                        s = pre;
                        pre = null;
                    }
                    if (s == null)
                    {
                        s = Connect(out why);
                    }
                    if (s == null)
                    {
                        return why;
                    }
                    using (s)
                    {
                        lock (Mu)
                        {
                            open = s;
                        }
                        try
                        {
                            byte[] msg = Message((byte)id, pathToUse);
                            sentMs = Dump.ElapsedMs;
                            requestedMs = sentMs;
                            // Test only: a slow runtime is simulated by a pause between the request time that is recorded
                            // and the write to the socket (macOS freezes 20 to 44 ms after the request). Unset: ignored.
                            long testDelay = Env.Long("DLA_TEST_FREEZE_DELAY_MS", 0);
                            if (testDelay > 0)
                            {
                                Thread.Sleep((int)Math.Min(testDelay, int.MaxValue));
                                sentMs = Dump.ElapsedMs;
                            }
                            s.Write(msg, 0, msg.Length);
                            s.Flush();
                            string? error = ReadAnswer(s, out uint hr);
                            if (error == null)
                            {
                                return null;
                            }
                            if (hr == UnknownCommand && id > 1)
                            {
                                continue;
                            }
                            return error;
                        }
                        finally
                        {
                            lock (Mu)
                            {
                                open = null;
                            }
                        }
                    }
                }
                return "the runtime knows none of the dump commands";
            }
            catch (Exception e)
            {
                return e.GetType().Name + ": " + e.Message;
            }
        }

        /// <summary>
        /// Connects to the endpoint ahead of the request and keeps the connection for it, so that the
        /// request goes out within a millisecond of the time asked for (finding the socket and
        /// connecting took 7 to 16 ms). A runtime that does not listen yet is tried again every 5 ms
        /// until <paramref name="untilMs"/> on the agent clock or until <paramref name="cancelled"/>.
        /// Without a connection the request connects by itself, as before.
        /// </summary>
        internal static void Preconnect(double untilMs, Func<bool> cancelled)
        {
            try
            {
                while (!cancelled())
                {
                    Stream? s = Connect(out string? why);
                    if (s != null)
                    {
                        lock (Mu)
                        {
                            pre = s;
                            open = s;
                        }
                        return;
                    }
                    if (Dump.ElapsedMs >= untilMs)
                    {
                        return;
                    }
                    Thread.Sleep(5);
                }
            }
            catch (Exception)
            {
                // The request connects by itself.
            }
        }

        /// <summary>
        /// Runs the code of a request once without sending anything (it compiles the code and finds the
        /// endpoint), so that the real request goes out within a few milliseconds of the time asked for.
        /// </summary>
        internal static void Warm()
        {
            try
            {
                Message(3, "x");
                if (!OperatingSystem.IsWindows())
                {
                    Directory.GetFiles(Path.GetTempPath(), "dotnet-diagnostic-" + Environment.ProcessId + "-*-socket");
                    new Socket(AddressFamily.Unix, SocketType.Stream, ProtocolType.Unspecified).Dispose();
                    var unused = new UnixDomainSocketEndPoint("/tmp/dla-warm");
                }
                // One real connection, closed at once: it compiles the connect path (5 ms or more the first time),
                // so the connection opened ahead of the request is quick and the poll for the bytes starts on time.
                Connect(out string? ignored, WarmConnectMs)?.Dispose();
            }
            catch (Exception)
            {
                // Only a warm-up.
            }
        }

        /// <summary>The message of dump command <paramref name="id"/> for a heap dump, header included.</summary>
        internal static byte[] Message(byte id, string path)
        {
            using (var payload = new MemoryStream())
            using (var w = new BinaryWriter(payload))
            {
                w.Write(path.Length + 1);
                w.Write(Encoding.Unicode.GetBytes(path + "\0"));
                w.Write(DumpTypeWithHeap);
                w.Write((uint)0);
                w.Flush();
                byte[] body = payload.ToArray();
                using (var all = new MemoryStream())
                using (var h = new BinaryWriter(all))
                {
                    h.Write(Encoding.ASCII.GetBytes("DOTNET_IPC_V1\0"));
                    h.Write(checked((ushort)(HeaderSize + body.Length)));
                    h.Write((byte)1); // command set: dump
                    h.Write(id);
                    h.Write((ushort)0);
                    h.Write(body);
                    h.Flush();
                    return all.ToArray();
                }
            }
        }

        private static string? NamedEndpoint(string dir, int pid)
        {
            try
            {
                if (!OperatingSystem.IsLinux())
                {
                    return null;
                }
                string stat = File.ReadAllText("/proc/self/stat");
                // The start time is field 22; the fields after the process name start at field 3.
                string[] rest = stat.Substring(stat.LastIndexOf(')') + 2).Split(' ');
                string path = Path.Combine(dir, "dotnet-diagnostic-" + pid + "-" + rest[19] + "-socket");
                return File.Exists(path) ? path : null;
            }
            catch (Exception)
            {
                return null;
            }
        }

        // The warm-up's connection waits at most this long: on Windows a connection to a pipe that does not exist waits
        // for the whole timeout, and the start-up hook waits for the warm-up before Main starts.
        private const int WarmConnectMs = 500;

        private static Stream? Connect(out string? why, int connectMs = 5000)
        {
            why = null;
            int pid = Environment.ProcessId;
            long timeoutMs = Math.Min(int.MaxValue, Env.Long("DLA_CAPTURE_TIMEOUT_SECS", 600) * 1000);
            try
            {
                if (OperatingSystem.IsWindows())
                {
                    // With the switch off the runtime opens no pipe, and a connection would wait for one until its timeout
                    // (5 s before Main started, seen on the Windows CI machines).
                    if (DiagnosticsSwitchedOff())
                    {
                        why = MissingEndpoint(@"\\.\pipe", pid, true);
                        return null;
                    }
                    var pipe = new NamedPipeClientStream(".", "dotnet-diagnostic-" + pid, PipeDirection.InOut, PipeOptions.None);
                    try
                    {
                        pipe.Connect(connectMs);
                    }
                    catch (Exception)
                    {
                        pipe.Dispose();
                        throw;
                    }
                    return pipe;
                }
                string dir = Path.GetTempPath();
                string? best = null;
                DateTime bestTime = DateTime.MinValue;
                // Where the temp directory is large, listing it takes 10 ms or more: on Linux the name is built from the
                // start time of the process (the runtime does the same), and the listing is the fallback.
                best = NamedEndpoint(dir, pid);
                foreach (string f in best != null ? Array.Empty<string>() : Directory.GetFiles(dir, "dotnet-diagnostic-" + pid + "-*-socket"))
                {
                    DateTime t = File.GetLastWriteTimeUtc(f);
                    if (best == null || t > bestTime)
                    {
                        best = f;
                        bestTime = t;
                    }
                }
                if (best == null)
                {
                    why = MissingEndpoint(dir, pid, DiagnosticsSwitchedOff());
                    return null;
                }
                var socket = new Socket(AddressFamily.Unix, SocketType.Stream, ProtocolType.Unspecified);
                try
                {
                    socket.SendTimeout = 5000;
                    socket.ReceiveTimeout = (int)timeoutMs;
                    socket.Connect(new UnixDomainSocketEndPoint(best));
                }
                catch (Exception)
                {
                    socket.Dispose();
                    throw;
                }
                return new NetworkStream(socket, true);
            }
            catch (Exception e)
            {
                why = "could not connect to the diagnostics endpoint: " + e.GetType().Name + ": " + e.Message;
                return null;
            }
        }

        private static string? ReadAnswer(Stream s, out uint hresult)
        {
            hresult = 0;
            byte[] head = ReadExact(s, HeaderSize);
            string magic = Encoding.ASCII.GetString(head, 0, 13);
            if (magic != "DOTNET_IPC_V1")
            {
                return "the answer of the runtime has an unknown header";
            }
            int size = BitConverter.ToUInt16(head, 14);
            byte[] payload = size > HeaderSize ? ReadExact(s, size - HeaderSize) : Array.Empty<byte>();
            byte commandId = head[17];
            if (commandId == 0)
            {
                return null;
            }
            if (payload.Length >= 4)
            {
                hresult = BitConverter.ToUInt32(payload, 0);
            }
            string text = "the runtime refused the dump request (HRESULT 0x" + hresult.ToString("X8") + ")";
            if (payload.Length >= 8)
            {
                int chars = BitConverter.ToInt32(payload, 4);
                if (chars > 1 && 8 + 2 * chars <= payload.Length)
                {
                    text += ": " + Encoding.Unicode.GetString(payload, 8, 2 * (chars - 1));
                }
            }
            return text;
        }

        private static byte[] ReadExact(Stream s, int count)
        {
            byte[] buf = new byte[count];
            int got = 0;
            while (got < count)
            {
                int n = s.Read(buf, got, count - got);
                if (n <= 0)
                {
                    throw new EndOfStreamException("the runtime closed the connection before it answered");
                }
                got += n;
            }
            return buf;
        }

        /// <summary>True when the environment of this process turns the runtime's diagnostics (or its IPC endpoint) off.</summary>
        internal static bool DiagnosticsSwitchedOff()
        {
            return Environment.GetEnvironmentVariable("DOTNET_EnableDiagnostics") == "0"
                || Environment.GetEnvironmentVariable("DOTNET_EnableDiagnostics_IPC") == "0"
                || Environment.GetEnvironmentVariable("COMPlus_EnableDiagnostics") == "0"
                || Environment.GetEnvironmentVariable("COMPlus_EnableDiagnostics_IPC") == "0";
        }

        /// <summary>The reason given when no endpoint file of the process is found: the switch hint only when the environment sets it.</summary>
        internal static string MissingEndpoint(string dir, int pid, bool switchedOff)
        {
            return "the runtime has no diagnostics endpoint in " + dir + " for process " + pid
                + (switchedOff
                    ? " (DOTNET_EnableDiagnostics or DOTNET_EnableDiagnostics_IPC is set to 0 in the environment of the process)"
                    : " (the runtime may not have opened it yet, or the run was ending)");
        }
    }
}
