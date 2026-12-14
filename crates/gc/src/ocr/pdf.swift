import AppKit
import Foundation
import PDFKit
import Vision

// Reads a PDF page by page for the folder source. One request per line, one
// JSON reply per line:
//
//     <mode> \t <path>
//
// `text` takes each page's text layer and OCRs only a page that has none.
// `ocr` renders every page and OCRs it, ignoring the text layer.
//
// The reply carries the page count and how many pages came from OCR, so the
// caller can name the route it took and record how much of it is OCR text.

func escape(_ s: String) -> String {
    var out = ""
    for ch in s.unicodeScalars {
        switch ch {
        case "\"": out += "\\\""
        case "\\": out += "\\\\"
        case "\n": out += "\\n"
        case "\r": out += "\\r"
        case "\t": out += "\\t"
        default:
            if ch.value < 0x20 {
                out += String(format: "\\u%04x", ch.value)
            } else {
                out.unicodeScalars.append(ch)
            }
        }
    }
    return out
}

func recognize(_ image: CGImage) -> String {
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.recognitionLanguages = ["zh-Hans", "zh-Hant", "en-US"]
    request.usesLanguageCorrection = true
    let handler = VNImageRequestHandler(cgImage: image, options: [:])
    do {
        try handler.perform([request])
    } catch {
        return ""
    }
    let observations = (request.results ?? []).sorted { a, b in
        let ay = a.boundingBox.origin.y, by = b.boundingBox.origin.y
        if abs(ay - by) > 0.01 { return ay > by }
        return a.boundingBox.origin.x < b.boundingBox.origin.x
    }
    var parts: [String] = []
    for obs in observations {
        guard let candidate = obs.topCandidates(1).first else { continue }
        parts.append(candidate.string)
    }
    return parts.joined(separator: "\n")
}

/// PDF points are 1/72 inch, so 300 DPI is this factor.
///
/// 200 DPI read the big `Summerland Primary School` header of a school report
/// as `Summertand`, and lost the lines of a rotated marriage certificate. At
/// 300 DPI both read right. 250 DPI also read them right; 400 DPI read the
/// header as `Summerlana`, so the value is tuned, not monotone. Measured
/// 2026-12-12, 10 documents, 61 key strings.
let RENDER_SCALE: CGFloat = 300.0 / 72.0

func render(_ page: PDFPage) -> CGImage? {
    let box = page.bounds(for: .mediaBox)
    let size = CGSize(width: box.width * RENDER_SCALE, height: box.height * RENDER_SCALE)
    if size.width < 1 || size.height < 1 { return nil }
    let image = page.thumbnail(of: size, for: .mediaBox)
    var rect = CGRect(origin: .zero, size: image.size)
    return image.cgImage(forProposedRect: &rect, context: nil, hints: nil)
}

/// The longest side a page may have when the second reader wants it.
///
/// A 300 DPI render of a large form is 148 megapixels (measured: the IR1263
/// scan). PP-OCRv6 resizes what it reads to 960 pixels on the long side anyway,
/// so a page that big is wasted memory and a decode failure. 4000 pixels keeps
/// every ordinary page at 300 DPI and only shrinks the oversized ones.
let SECOND_READER_MAX_PIXELS: CGFloat = 4000

func renderCapped(_ page: PDFPage) -> CGImage? {
    let box = page.bounds(for: .mediaBox)
    var scale = RENDER_SCALE
    let longest = max(box.width, box.height) * scale
    if longest > SECOND_READER_MAX_PIXELS {
        scale *= SECOND_READER_MAX_PIXELS / longest
    }
    let size = CGSize(width: box.width * scale, height: box.height * scale)
    if size.width < 1 || size.height < 1 { return nil }
    let image = page.thumbnail(of: size, for: .mediaBox)
    var rect = CGRect(origin: .zero, size: image.size)
    return image.cgImage(forProposedRect: &rect, context: nil, hints: nil)
}

/// Render one page to a PNG file, for the second reader (`gc`'s PP-OCRv6
/// pass). The payload is `<pdf path>\t<page index, 0-based>\t<out.png>`.
func renderPage(_ payload: String) -> String {
    let parts = payload.split(separator: "\t", omittingEmptySubsequences: false).map(String.init)
    guard parts.count == 3, let index = Int(parts[1]) else {
        return "{\"ok\":false,\"error\":\"expected path, page index and output file\"}"
    }
    guard let doc = PDFDocument(url: URL(fileURLWithPath: parts[0])) else {
        return "{\"ok\":false,\"error\":\"PDFKit cannot open this file\"}"
    }
    guard let page = doc.page(at: index) else {
        return "{\"ok\":false,\"error\":\"no such page\"}"
    }
    guard let image = renderCapped(page) else {
        return "{\"ok\":false,\"error\":\"cannot render the page\"}"
    }
    let rep = NSBitmapImageRep(cgImage: image)
    guard let data = rep.representation(using: .png, properties: [:]) else {
        return "{\"ok\":false,\"error\":\"cannot encode the page\"}"
    }
    do {
        try data.write(to: URL(fileURLWithPath: parts[2]))
    } catch {
        return "{\"ok\":false,\"error\":\"cannot write the page: \(escape("\(error)"))\"}"
    }
    return "{\"ok\":true,\"page_count\":\(doc.pageCount)}"
}

func handle(_ mode: String, _ path: String) -> String {
    if mode == "page" {
        return renderPage(path)
    }
    guard let doc = PDFDocument(url: URL(fileURLWithPath: path)) else {
        return "{\"ok\":false,\"error\":\"PDFKit cannot open this file\"}"
    }
    let count = doc.pageCount
    var pages: [String] = []
    var ocrPages = 0
    for index in 0..<count {
        guard let page = doc.page(at: index) else { continue }
        var text = mode == "ocr" ? "" : (page.string ?? "")
        var fromOcr = false
        if text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            if let image = render(page) {
                text = recognize(image)
                ocrPages += 1
                fromOcr = true
            }
        }
        pages.append("{\"text\":\"\(escape(text))\",\"ocr\":\(fromOcr)}")
    }
    return "{\"ok\":true,\"page_count\":\(count),\"ocr_pages\":\(ocrPages),"
        + "\"pages\":[\(pages.joined(separator: ","))]}"
}

setvbuf(stdout, nil, _IOLBF, 0)
while let line = readLine(strippingNewline: true) {
    if line.isEmpty { continue }
    if line == "\u{4}" { break }
    // Everything after the mode is the payload: a path, or `page`'s
    // `<path>\t<index>\t<out.png>`.
    let parts = line.split(separator: "\t", maxSplits: 1, omittingEmptySubsequences: false)
        .map(String.init)
    guard parts.count == 2 else {
        print("{\"ok\":false,\"error\":\"expected mode and path\"}")
        continue
    }
    print(handle(parts[0], parts[1]))
}
