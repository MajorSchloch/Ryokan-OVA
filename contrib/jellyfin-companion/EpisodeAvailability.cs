using System.Text.Json;
using MediaBrowser.Controller.Entities.TV;

namespace Jellyfin.Plugin.RyokanCompanion;

// Separate from the registration. Transfer progress must never change a
// layout, schedule a library scan or authorize a new playback target.
internal sealed class EpisodeAvailabilityCache
{
    private sealed record Snapshot(int SchemaVersion, long GeneratedAt, Entry[] Releases, string? Kind,
        JsonElement Seasons = default);
    internal sealed record SeasonHint(int SourceProviderId, string Alias, int? Total,
        bool SingleMainSeason = false, int[]? Upcoming = null, JsonElement NextAiring = default);
    private sealed record Entry(int SourceProviderId, string Alias, Dictionary<int, string> Episodes);
    private static readonly JsonSerializerOptions Options = new(FranchiseGuide.JsonOptions) { AllowDuplicateProperties = false };

    private readonly object gate = new();
    private (string Path, DateTime Write, long Length) stamp;
    private long generated;
    private Dictionary<int, Entry> entries = [];

    private Dictionary<string, SeasonHint> seasons = [];

    private static Dictionary<string, SeasonHint> ReadSeasons(JsonElement value)
    {
        if (value.ValueKind != JsonValueKind.Array) return [];
        try
        {
            var hints = new Dictionary<string, SeasonHint>(StringComparer.OrdinalIgnoreCase);
            var ids = new HashSet<int>();
            foreach (var row in value.EnumerateArray())
            {
                if (row.Deserialize<SeasonHint>(Options) is not { } season
                    || season.SourceProviderId == 0 || !FranchiseGuide.IsPlainName(season.Alias)
                    || season.Upcoming is { } dates && (dates.Length > EpisodeAvailability.MaxEpisode
                        || dates.Any(n => n < 1 || n > (season.Total ?? EpisodeAvailability.MaxEpisode))
                        || dates.Distinct().Count() != dates.Length)
                    || !ids.Add(season.SourceProviderId) || !hints.TryAdd(season.Alias, season)) return [];
            }
            return hints;
        }
        catch (JsonException) { return []; }
    }

    // Called under gate. Parse the optional display hints separately so bad
    // counter metadata cannot change the playback boundaries.
    private bool Load(string root, long now)
    {
        var path = Path.Combine(root, ".ryokan-availability.json");
        var file = new FileInfo(path);
        if (!file.Exists || file.LinkTarget is not null) return false;
        var current = (path, file.LastWriteTimeUtc, file.Length);
        if (current != stamp)
        {
            var data = FranchiseGuide.ReadJson<Snapshot>(path, 8 * 1024 * 1024, Options);
            var next = new Dictionary<int, Entry>();
            var aliases = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            if (data.SchemaVersion != 1 || data.Kind != "ryokan-availability"
                || data.Releases is null) return false;
            foreach (var row in data.Releases)
            {
                if (row is null || row.SourceProviderId == 0 || !FranchiseGuide.IsPlainName(row.Alias)
                    || !next.TryAdd(row.SourceProviderId, row) || !aliases.Add(row.Alias)
                    || row.Episodes is null || row.Episodes.Any(pair => pair.Key is <= 0 or > EpisodeAvailability.MaxEpisode ||
                        pair.Value is not ("unmonitored" or "pending" or "validating" or "held" or "required"
                            or "upcoming"))) return false;
            }
            seasons = ReadSeasons(data.Seasons);
            entries = next;
            generated = data.GeneratedAt;
            stamp = current;
        }
        return generated > 0 && generated <= now + 60;
    }

    internal SeasonHint? CounterHint(string root, string alias)
    {
        lock (gate)
        {
            var now = DateTimeOffset.UtcNow.ToUnixTimeSeconds();
            if (!Load(root, now) || generated < now - 300
                || !seasons.TryGetValue(alias, out var hint) || hint.Alias != alias) return null;
            return hint;
        }
    }

    internal EpisodeAvailability Read(NativeRegistration group)
    {
        if (group.Guide is not { } guide || group.Layout.Seasons.FirstOrDefault() is not { } first
            || Path.GetDirectoryName(first.SourceFolder) is not { } root || !Path.IsPathFullyQualified(root))
            return EpisodeAvailability.Empty;

        lock (gate)
        {
            try
            {
                var now = DateTimeOffset.UtcNow.ToUnixTimeSeconds();
                if (!Load(root, now)) return EpisodeAvailability.Empty;
                var result = new Dictionary<int, IReadOnlyDictionary<int, string>>();
                foreach (var release in guide.Releases)
                {
                    if (release.SourceProviderId is not int id || !entries.TryGetValue(id, out var row)
                        || row.Alias != release.Alias || release.SpecialSource is not null) continue;
                    if (group.Layout.Seasons.Any(s => !s.IsSpecials && s.AniListId == release.AniListId
                        && s.SourceFolder != Path.Combine(root, row.Alias))) continue;
                    result[release.AniListId] = row.Episodes;
                }
                // A stale transfer label must not clear a known boundary when
                // Ryokan is offline. Keep the last explicit monitoring choices.
                return new EpisodeAvailability(result, generated >= now - 300);
            }
            catch (Exception error) when (error is JsonException or IOException or InvalidDataException or UnauthorizedAccessException)
            {
                return EpisodeAvailability.Empty;
            }
        }
    }
}

internal sealed class EpisodeAvailability(Dictionary<int, IReadOnlyDictionary<int, string>> releases, bool fresh = true)
{
    internal const int MaxEpisode = 5000; // Ryokan MAX_PLAUSIBLE_EPISODES
    internal static readonly EpisodeAvailability Empty = new([]);
    internal bool HasData => releases.Count != 0;
    internal string? Status(int release, int episode)
    {
        var value = releases.GetValueOrDefault(release)?.GetValueOrDefault(episode);
        return fresh || value is null or "unmonitored" ? value : "required";
    }

    // Keep progress hints private if the indexed season or episode is
    // unavailable to this viewer. Unknown slots still stop the guide.
    internal void Restrict(NativeSeason season, bool visible, IReadOnlyDictionary<string, Episode> episodes)
    {
        if (season.IsSpecials || !releases.TryGetValue(season.AniListId, out var slots)) return;
        if (!visible)
        {
            releases.Remove(season.AniListId);
            return;
        }
        var hidden = season.Videos.Where(v => !episodes.ContainsKey(v.TargetPath)).ToArray();
        if (hidden.Length > 0)
            releases[season.AniListId] = slots.Where(pair => !hidden.Any(video => video.Number <= pair.Key
                && (video.End ?? video.Number) >= pair.Key)).ToDictionary();
    }
    internal IEnumerable<int> Monitored(int release) =>
        releases.TryGetValue(release, out var states)
            ? states.Where(pair => pair.Value != "unmonitored").Select(pair => pair.Key).Order()
            : [];

    internal sealed record Absence(string Label, bool Missing = false);

    // Only describe an absent release, never one hidden by the viewer's
    // permissions. A catalog entry can exist without a Ryokan library row.
    internal Absence? AbsentReason(FranchiseGuide guide, GuideRelease release)
    {
        if (release.SpecialSource is not null) return null;
        if (release.SourceProviderId is null && release.Alias is null && guide.MetadataReleaseIds is not null
            && guide.FranchiseId.StartsWith("ryokan:", StringComparison.Ordinal))
            return new("Not added to Ryokan", Missing: true);
        var total = release.Episodes ?? (release.Format == ReleaseFormat.Movie ? 1 : (int?)null);
        for (var n = 1; n <= (total ?? 1) && n <= MaxEpisode; n++)
        {
            var status = Status(release.AniListId, n);
            if (status == "unmonitored") continue;
            // Stale transfer states still block the queue, but no longer
            // establish why the file isn't available.
            if (!fresh || status is null) return null;
            var label = status switch
            {
                "upcoming" => "Upcoming",
                "required" => "Monitored, no file yet",
                _ => Reason(status).TrimEnd('.')
            };
            // A transfer for the first missing episode need not cover its
            // neighbours. Scope the text to that episode for mixed seasons.
            if (total is null or > MaxEpisode || n > 1 || Enumerable.Range(1, total.Value)
                .Any(i => Status(release.AniListId, i) != status))
                label = $"Episode {n} · {label}";
            return new(label, Missing: status == "required");
        }
        return total is > 0 and <= MaxEpisode ? new("Unmonitored") : null;
    }

    // A real grouped file wins over an in-flight upgrade. The downloader's
    // state, even "complete", is never evidence that a new file can play.
    internal static bool Playable(NativeRegistration group, Episode item) =>
        group.Layout.Seasons.Where(season => season.Number == item.ParentIndexNumber)
            .SelectMany(season => season.Videos).Any(video => video.TargetPath == item.Path
                && video.Number == item.IndexNumber && (video.End ?? video.Number) == (item.IndexNumberEnd ?? video.Number)
                && Playable(video));

    internal static bool Playable(NativeVideo video)
    {
        try
        {
            return new FileInfo(video.TargetPath).LinkTarget == video.SourcePath
                && new FileInfo(video.SourcePath) is { Exists: true, Length: > 0 };
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            return false;
        }
    }

    internal static string Reason(string? status) => status switch
    {
        "pending" => "Download or import pending.",
        "validating" => "Awaiting verification or import.",
        "held" => "Import held for review.",
        "upcoming" => "This episode has not aired yet.",
        _ => "This episode is unavailable."
    };
}
