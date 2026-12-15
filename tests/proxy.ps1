param([int]$Port = 8888, [string]$Log = "$PSScriptRoot\proxy.log")

$src = @'
using System;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Threading;

public class RdmProxy
{
    private TcpListener listener;
    private string logPath;

    public RdmProxy(int port, string logPath) { listener = new TcpListener(IPAddress.Loopback, port); this.logPath = logPath; }

    private void Log(string s)
    {
        try { File.AppendAllText(logPath, DateTime.UtcNow.ToString("HH:mm:ss.fff") + " " + s + "\r\n"); } catch { }
    }

    public void Start()
    {
        listener.Start(64);
        Thread t = new Thread(AcceptLoop);
        t.IsBackground = true;
        t.Start();
    }

    private void AcceptLoop()
    {
        while (true)
        {
            try
            {
                TcpClient c = listener.AcceptTcpClient();
                Thread th = new Thread(delegate() { Handle(c); });
                th.IsBackground = true;
                th.Start();
            }
            catch { }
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

    private static void Pump(NetworkStream from, NetworkStream to, TcpClient a, TcpClient b)
    {
        byte[] buf = new byte[65536];
        try
        {
            int n;
            while ((n = from.Read(buf, 0, buf.Length)) > 0)
            {
                to.Write(buf, 0, n);
                to.Flush();
            }
        }
        catch { }
        finally
        {
            try { a.Close(); } catch { }
            try { b.Close(); } catch { }
        }
    }

    private void Tunnel(TcpClient client, TcpClient upstream)
    {
        NetworkStream cs = client.GetStream();
        NetworkStream us = upstream.GetStream();
        Thread a = new Thread(delegate() { Pump(cs, us, client, upstream); });
        Thread b = new Thread(delegate() { Pump(us, cs, client, upstream); });
        a.IsBackground = true; b.IsBackground = true;
        a.Start(); b.Start();
        a.Join(); b.Join();
    }

    private void Handle(TcpClient client)
    {
        try
        {
            client.NoDelay = true;
            NetworkStream cs = client.GetStream();
            string raw = ReadHeaders(cs);
            if (raw.Length == 0) { client.Close(); return; }
            string[] lines = raw.Split(new string[] { "\r\n" }, StringSplitOptions.None);
            string[] parts = lines[0].Split(' ');
            string method = parts.Length > 0 ? parts[0] : "";
            string target = parts.Length > 1 ? parts[1] : "";
            Log(method + " " + target);

            if (method == "CONNECT")
            {
                int colon = target.LastIndexOf(':');
                string host = colon > 0 ? target.Substring(0, colon) : target;
                int port = colon > 0 ? int.Parse(target.Substring(colon + 1)) : 443;
                TcpClient up = new TcpClient();
                up.Connect(host, port);
                byte[] ok = Encoding.ASCII.GetBytes("HTTP/1.1 200 Connection Established\r\n\r\n");
                cs.Write(ok, 0, ok.Length);
                Tunnel(client, up);
                return;
            }

            if (target.StartsWith("http://", StringComparison.OrdinalIgnoreCase))
            {
                Uri u = new Uri(target);
                int port = u.Port;
                TcpClient up = new TcpClient();
                up.Connect(u.Host, port);

                StringBuilder sb = new StringBuilder();
                sb.Append(method + " " + u.PathAndQuery + " HTTP/1.1\r\n");
                for (int i = 1; i < lines.Length; i++)
                {
                    if (lines[i].Length == 0) continue;
                    if (lines[i].StartsWith("Proxy-Connection:", StringComparison.OrdinalIgnoreCase)) continue;
                    if (lines[i].StartsWith("Proxy-Authorization:", StringComparison.OrdinalIgnoreCase)) continue;
                    sb.Append(lines[i] + "\r\n");
                }
                sb.Append("\r\n");
                byte[] req = Encoding.ASCII.GetBytes(sb.ToString());
                NetworkStream us = up.GetStream();
                us.Write(req, 0, req.Length);
                us.Flush();
                Tunnel(client, up);
                return;
            }

            byte[] bad = Encoding.ASCII.GetBytes("HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
            cs.Write(bad, 0, bad.Length);
            client.Close();
        }
        catch (Exception e)
        {
            Log("ERR " + e.Message);
            try { client.Close(); } catch { }
        }
    }
}
'@

Add-Type -TypeDefinition $src -Language CSharp
$p = New-Object RdmProxy($Port, $Log)
$p.Start()
"proxy listening on 127.0.0.1:$Port"
while ($true) { Start-Sleep -Seconds 60 }
