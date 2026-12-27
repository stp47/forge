"""Local HTTP assets and document fixtures shared by the browser probes."""

import http.server
import io
from pathlib import Path
import threading
import zipfile

STATIC = Path(__file__).resolve().parents[1] / "static"
TEMPLATES = STATIC.parent / "crates/client/web"
MOCK = Path(__file__).with_name("stream_mock.js").read_text(encoding="utf-8")


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True

    def handle(self):
        try:
            super().handle()
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            pass

    def do_GET(self):
        path = self.path.partition("?")[0]
        blob = self.server.assets.get(path)
        if blob is None:
            self.send_error(404)
            return
        self.send_response(200)
        mime = {"/": "text/html", ".wasm": "application/wasm", ".js": "text/javascript",
                ".css": "text/css", ".woff2": "font/woff2", ".svg": "image/svg+xml"}.get(
                    Path(path).suffix or path, "application/octet-stream")
        self.send_header("Content-Type", mime)
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(blob)))
        self.end_headers()
        self.wfile.write(blob)

    def log_message(self, *args):
        pass


def static_assets():
    assets = {"/": (TEMPLATES / "index.html").read_bytes()}
    for name in ("app.css", "boot.js", "pkg/document-worker.js"):
        assets["/" + name] = (TEMPLATES / name).read_bytes()
    for path in [STATIC / "favicon.svg", *STATIC.glob("font/*.woff2")]:
        assets["/" + path.relative_to(STATIC).as_posix()] = path.read_bytes()
    return assets


def module_assets(package, module):
    return {"/pkg/" + name: (package / name).read_bytes()
            for name in (module + ".js", module + "_bg.wasm")}


def serve_assets(context, package, *, documents=False):
    assets = static_assets()
    assets.update(module_assets(package, "forge_client"))
    if documents:
        assets.update(module_assets(package, "forge_documents"))
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.assets = assets
    thread = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
    thread.start()

    def close(*_):
        server.shutdown()
        server.server_close()
        thread.join()

    context.once("close", close)
    return f"http://127.0.0.1:{server.server_port}/"


def docx_fixture(paragraphs=1):
    data = io.BytesIO()
    with zipfile.ZipFile(data, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        archive.writestr("[Content_Types].xml", """<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
        <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>""")
        archive.writestr("_rels/.rels", """<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
        <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>""")
        body = "".join(f"<w:p><w:r><w:t>Forge document fixture {i}</w:t></w:r></w:p>"
                       for i in range(paragraphs))
        archive.writestr("word/document.xml", f"""<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
        <w:body>{body}</w:body></w:document>""")
    return data.getvalue()


def xlsx_fixture():
    data = io.BytesIO()
    rel = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
    ns = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
    with zipfile.ZipFile(data, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        archive.writestr("[Content_Types].xml", """<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
        <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
        <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>""")
        for path, kind, target in [("_rels/.rels", "officeDocument", "xl/workbook.xml"),
                                   ("xl/_rels/workbook.xml.rels", "worksheet", "worksheets/sheet1.xml")]:
            archive.writestr(path, f"""<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="{rel}/{kind}" Target="{target}"/></Relationships>""")
        archive.writestr("xl/workbook.xml", f"""<workbook xmlns="{ns}" xmlns:r="{rel}">
        <sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets></workbook>""")
        archive.writestr("xl/worksheets/sheet1.xml", f"""<worksheet xmlns="{ns}"><sheetData>
        <row r="1"><c r="A1" t="inlineStr"><is><t>café 🦀</t></is></c></row>
        <row r="2"><c r="A2"><v>314</v></c></row></sheetData></worksheet>""")
    return data.getvalue()
