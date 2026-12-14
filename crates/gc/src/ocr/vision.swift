import Foundation
import Vision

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

func recognize(_ path: String) -> String {
    let url = URL(fileURLWithPath: path)
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.recognitionLanguages = ["zh-Hans", "zh-Hant", "en-US"]
    request.usesLanguageCorrection = true
    let handler = VNImageRequestHandler(url: url, options: [:])
    do {
        try handler.perform([request])
    } catch {
        return "{\"ok\":false,\"error\":\"\(escape("\(error)"))\"}"
    }
    let observations = (request.results ?? []).sorted { a, b in
        let ay = a.boundingBox.origin.y, by = b.boundingBox.origin.y
        if abs(ay - by) > 0.01 { return ay > by }
        return a.boundingBox.origin.x < b.boundingBox.origin.x
    }
    var parts: [String] = []
    for obs in observations {
        guard let candidate = obs.topCandidates(1).first else { continue }
        let b = obs.boundingBox
        parts.append(
            "{\"text\":\"\(escape(candidate.string))\",\"confidence\":\(candidate.confidence),"
                + "\"x\":\(b.origin.x),\"y\":\(b.origin.y),\"w\":\(b.size.width),\"h\":\(b.size.height)}"
        )
    }
    return "{\"ok\":true,\"lines\":[\(parts.joined(separator: ","))]}"
}

setvbuf(stdout, nil, _IOLBF, 0)
while let line = readLine(strippingNewline: true) {
    if line.isEmpty { continue }
    if line == "\u{4}" { break }
    print(recognize(line))
}
