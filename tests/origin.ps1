param(
  [int]$Port = 8770,
  [string]$Root = "$PSScriptRoot\tmp",
  [string]$Log = "$PSScriptRoot\origin.log",
  [int]$ThrottleMs = 5
)

$src = @'
using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Threading;

public class RdmOrigin
{
    private TcpListener listener;
    private string root;
    private string logPath;
    private int throttleMs;
    private object gate = new object();
    private Dictionary<string, int> counters = new Dictionary<string, int>();
    private string etag = "\"rdm-origin-v1\"";
    private DateTime lastMod = new DateTime(2026, 1, 2, 3, 4, 5, DateTimeKind.Utc);

    public RdmOrigin(int port, string root, string logPath, int throttleMs)
    {
        this.root = root;
        this.logPath = logPath;
        this.throttleMs = throttleMs;
        this.listener = new TcpListener(IPAddress.Loopback, port);
    }

    public void Start()
    {
        listener.Start(128);
        Thread t = new Thread(AcceptLoop);
        t.IsBackground = true;
        t.Start();
    }

    private void Log(string s)
    {
        lock (gate) { File.AppendAllText(logPath, DateTime.UtcNow.ToString("HH:mm:ss.fff") + " " + s + "\r\n"); }
    }

    private int Next(string key)
    {
        lock (gate)
        {
            int n;
            counters.TryGetValue(key, out n);
            counters[key] = n + 1;
            return n;
        }
    }

    private void AcceptLoop()
    {
        while (true)
        {
            try
            {
                TcpClient c = listener.AcceptTcpClient();
                int id = Next("conn");
                Thread th = new Thread(delegate() { Handle(c, id); });
                th.IsBackground = true;
                th.Start();
            }
            catch (Exception e) { Log("ACCEPT-ERR " + e.Message); }
        }
    }

    private string ReadHeaders(NetworkStream ns)
    {
        MemoryStream ms = new MemoryStream();
        int state = 0;
        while (ms.Length < 65536)
        {
            int b = ns.ReadByte();
            if (b < 0) break;
            ms.WriteByte((byte)b);
            if (state == 0 && b == 13) state = 1;
            else if (state == 1 && b == 10) state = 2;
            else if (state == 2 && b == 13) state = 3;
            else if (state == 3 && b == 10) break;
            else state = 0;
        }
        return Encoding.ASCII.GetString(ms.ToArray());
    }

    private void Write(NetworkStream ns, string s)
    {
        byte[] b = Encoding.ASCII.GetBytes(s);
        ns.Write(b, 0, b.Length);
    }

    private void Handle(TcpClient c, int id)
    {
        Log("CONNECT conn=" + id);
        try
        {
            c.NoDelay = true;
            NetworkStream ns = c.GetStream();
            ns.ReadTimeout = 120000;

            while (true)
            {
                string raw = ReadHeaders(ns);
                if (raw.Length == 0) break;
                string[] lines = raw.Split(new string[] { "\r\n" }, StringSplitOptions.None);
                string reqLine = lines.Length > 0 ? lines[0] : "";
                Dictionary<string, string> h = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
                for (int i = 1; i < lines.Length; i++)
                {
                    int p = lines[i].IndexOf(':');
                    if (p > 0) h[lines[i].Substring(0, p).Trim()] = lines[i].Substring(p + 1).Trim();
                }
                string[] parts = reqLine.Split(' ');
                string method = parts.Length > 0 ? parts[0] : "?";
                string target = parts.Length > 1 ? parts[1] : "/";
                string path = target;
                int qi = path.IndexOf('?');
                if (qi >= 0) path = path.Substring(0, qi);
                string[] segs = path.TrimStart('/').Split('/');
                string scenario = (segs.Length > 0 ? segs[0] : "").ToLowerInvariant();
                string rangeHdr = h.ContainsKey("Range") ? h["Range"] : null;
                bool isProbe = rangeHdr == "bytes=0-0";
                Log("REQ conn=" + id + " scenario=" + scenario + " " + reqLine
                    + " cookie=" + (h.ContainsKey("Cookie") ? "yes" : "no")
                    + " auth=" + (h.ContainsKey("Authorization") ? "yes" : "no"));

                if (scenario == "notfound")
                {
                    Write(ns, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n");
                    Log("RESP conn=" + id + " status=404");
                    continue;
                }
                if (scenario == "redirect")
                {
                    Write(ns, "HTTP/1.1 302 Found\r\nLocation: /normal/test.bin\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n");
                    Log("RESP conn=" + id + " status=302");
                    continue;
                }
                if (scenario == "auth")
                {
                    string a = h.ContainsKey("Authorization") ? h["Authorization"] : "";
                    if (a != "Basic dXNlcjpwYXNz")
                    {
                        Write(ns, "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"rdm\"\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n");
                        Log("RESP conn=" + id + " status=401");
                        continue;
                    }
                }
                if (scenario == "retry" && rangeHdr != null && !isProbe && Next("retry") < 2)
                {
                    Write(ns, "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n");
                    Log("RESP conn=" + id + " status=429");
                    continue;
                }

                string file = Path.Combine(root, "test.bin");
                long total = new FileInfo(file).Length;
                bool honor = !(scenario == "norange" || scenario == "chunked");
                if (scenario == "flaky" && Next("flaky") >= 2) honor = false;

                long start = 0, end = total - 1;
                bool partial = false;
                if (honor && rangeHdr != null)
                {
                    string rv = rangeHdr.Trim();
                    if (rv.StartsWith("bytes=", StringComparison.OrdinalIgnoreCase))
                    {
                        string spec = rv.Substring(6).Split(',')[0].Trim();
                        int dash = spec.IndexOf('-');
                        if (dash >= 0)
                        {
                            string a = spec.Substring(0, dash);
                            string b = spec.Substring(dash + 1);
                            long s0, e0;
                            if (a.Length == 0)
                            {
                                long suffix;
                                if (long.TryParse(b, out suffix)) { start = Math.Max(0, total - suffix); end = total - 1; partial = true; }
                            }
                            else if (long.TryParse(a, out s0))
                            {
                                start = s0;
                                end = (b.Length > 0 && long.TryParse(b, out e0)) ? Math.Min(e0, total - 1) : total - 1;
                                partial = true;
                            }
                        }
                    }
                }

                if (h.ContainsKey("If-Range"))
                {
                    string ir = h["If-Range"];
                    bool match = (ir == etag);
                    DateTime d;
                    if (!match && DateTime.TryParse(ir, CultureInfo.InvariantCulture, DateTimeStyles.AdjustToUniversal | DateTimeStyles.AssumeUniversal, out d))
                        match = (Math.Abs((d - lastMod).TotalSeconds) < 2);
                    if (!match) { partial = false; start = 0; end = total - 1; Log("IFRANGE-MISMATCH conn=" + id); }
                }

                bool valid = end >= start && start >= 0 && start < total;
                int status = valid ? (partial ? 206 : 200) : 416;
                long len = valid ? (end - start + 1) : 0;

                StringBuilder sb = new StringBuilder();
                sb.Append("HTTP/1.1 " + status + (status == 206 ? " Partial Content" : status == 416 ? " Range Not Satisfiable" : " OK") + "\r\n");
                sb.Append("Date: " + DateTime.UtcNow.ToString("r") + "\r\n");
                sb.Append("Server: rdm-origin\r\n");
                sb.Append("Content-Type: application/octet-stream\r\n");
                if (honor) sb.Append("Accept-Ranges: bytes\r\n");
                sb.Append("ETag: " + etag + "\r\n");
                sb.Append("Last-Modified: " + lastMod.ToString("r") + "\r\n");
                if (scenario == "cookie") sb.Append("Set-Cookie: sid=ok; Path=/\r\n");
                if (scenario == "utf8") sb.Append("Content-Disposition: attachment; filename*=UTF-8''%E0%B8%97%E0%B8%94%E0%B8%AA%E0%B8%AD%E0%B8%9A.bin\r\n");
                if (status == 416) sb.Append("Content-Range: bytes */" + total + "\r\n");
                else if (partial) sb.Append("Content-Range: bytes " + start + "-" + end + "/" + total + "\r\n");
                bool chunked = scenario == "chunked" && method != "HEAD";
                if (chunked) sb.Append("Transfer-Encoding: chunked\r\n");
                else sb.Append("Content-Length: " + len + "\r\n");
                sb.Append("Connection: keep-alive\r\n\r\n");
                Write(ns, sb.ToString());
                Log("RESP conn=" + id + " status=" + status + " range=" + start + "-" + end + "/" + total + " len=" + len + " chunked=" + chunked);

                if (method == "HEAD" || status == 416 || len == 0) continue;

                if (chunked)
                {
                    using (FileStream fs = new FileStream(file, FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
                    {
                        byte[] buf = new byte[65536];
                        int n;
                        while ((n = fs.Read(buf, 0, buf.Length)) > 0)
                        {
                            Write(ns, n.ToString("x") + "\r\n");
                            ns.Write(buf, 0, n);
                            Write(ns, "\r\n");
                            if (throttleMs > 0) Thread.Sleep(throttleMs);
                        }
                    }
                    Write(ns, "0\r\n\r\n");
                    Log("DONE conn=" + id + " chunked=yes");
                    continue;
                }

                if (scenario == "stall" && !isProbe && Next("stall") == 0)
                {
                    using (FileStream fs = new FileStream(file, FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
                    {
                        fs.Seek(start, SeekOrigin.Begin);
                        byte[] b = new byte[65536];
                        int n = fs.Read(b, 0, b.Length);
                        ns.Write(b, 0, n);
                    }
                    Log("STALL conn=" + id);
                    Thread.Sleep(120000);
                    return;
                }

                long sendLen = len;
                if (scenario == "drop" && !isProbe && Next("drop") == 0) sendLen = Math.Max(1, len / 2);

                using (FileStream fs = new FileStream(file, FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
                {
                    fs.Seek(start, SeekOrigin.Begin);
                    byte[] buf = new byte[65536];
                    long left = sendLen;
                    long sent = 0;
                    while (left > 0)
                    {
                        int n = fs.Read(buf, 0, (int)Math.Min(buf.Length, left));
                        if (n <= 0) break;
                        ns.Write(buf, 0, n);
                        left -= n;
                        sent += n;
                        if (throttleMs > 0) Thread.Sleep(throttleMs);
                    }
                    Log("DONE conn=" + id + " sent=" + sent + "/" + len + (sent < len ? " SHORT" : ""));
                }
                if (sendLen < len) return; // drop: close the connection mid-body
            }
        }
        catch (Exception e) { Log("ERR conn=" + id + " " + e.GetType().Name + ": " + e.Message); }
        finally
        {
            try { c.Close(); } catch {}
            Log("CLOSE conn=" + id);
        }
    }
}
'@

Add-Type -TypeDefinition $src -Language CSharp
$srv = New-Object RdmOrigin($Port, $Root, $Log, $ThrottleMs)
$srv.Start()
"listening on $Port root=$Root log=$Log throttle=$ThrottleMs"
while ($true) { Start-Sleep -Seconds 60 }
