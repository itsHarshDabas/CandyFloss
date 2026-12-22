import http.server,os,re
os.chdir('web')
class H(http.server.SimpleHTTPRequestHandler):
    protocol_version='HTTP/1.1'
    def log_message(s,*a):pass
    def do_GET(s):
        r=s.headers.get('Range'); p=s.translate_path(s.path)
        if not r or not os.path.isfile(p): return super().do_GET()
        n=os.path.getsize(p); a,b=re.match(r'bytes=(\d+)-(\d*)',r).groups(); a=int(a); b=int(b) if b else n-1
        s.send_response(206); s.send_header('Content-Type',s.guess_type(p)); s.send_header('Accept-Ranges','bytes')
        s.send_header('Content-Range',f'bytes {a}-{b}/{n}'); s.send_header('Content-Length',str(b-a+1)); s.end_headers()
        with open(p,'rb') as f:
            f.seek(a); left=b-a+1
            try:
                while left>0:
                    d=f.read(min(65536,left)); 
                    if not d:break
                    s.wfile.write(d); left-=len(d)
            except Exception: pass
http.server.ThreadingHTTPServer(('127.0.0.1',8099),H).serve_forever()
