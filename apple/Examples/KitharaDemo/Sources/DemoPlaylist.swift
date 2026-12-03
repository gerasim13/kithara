import Foundation
import Kithara

struct DemoPlaylist {
    struct Track: Decodable {
        let id: String
        let title: String
        let url: String
        let grid: String
    }

    let tracks: [Track]
    let directory: URL

    static func load(bundle: Bundle = .main) throws -> DemoPlaylist {
        guard let url = bundle.url(
            forResource: "playlist", withExtension: "json", subdirectory: "MixPlaylist"
        ) else {
            throw CocoaError(.fileNoSuchFile, userInfo: [NSFilePathErrorKey: "MixPlaylist/playlist.json"])
        }
        return try load(from: url)
    }

    static func load(from url: URL) throws -> DemoPlaylist {
        let tracks = try JSONDecoder().decode([Track].self, from: Data(contentsOf: url))
        let playlist = DemoPlaylist(tracks: tracks, directory: url.deletingLastPathComponent())
        for track in playlist.tracks {
            let grid = try playlist.gridURL(for: track)
            guard !grid.isFileURL || FileManager.default.fileExists(atPath: grid.path) else {
                throw CocoaError(.fileNoSuchFile, userInfo: [
                    NSFilePathErrorKey: grid.path,
                    NSLocalizedDescriptionKey: "Missing beat grid for track \(track.id).",
                ])
            }
        }
        return playlist
    }

    func gridURL(for track: Track) throws -> URL {
        guard !track.grid.isEmpty,
              let value = URL(string: track.grid, relativeTo: directory)?.absoluteURL,
              value.isFileURL || (["http", "https"].contains(value.scheme?.lowercased() ?? "") && value.host != nil) else {
            throw CocoaError(.coderReadCorrupt, userInfo: [NSLocalizedDescriptionKey: "Invalid beat-grid URL for track \(track.id)."])
        }
        return value
    }

    func gridSource(for track: Track) throws -> BeatGridSource {
        let url = try gridURL(for: track)
        if url.isFileURL { return .file(path: url.path, format: .beatGridJson) }
        return .url(url: url.absoluteString, format: .beatGridJson, headers: [:])
    }
}
