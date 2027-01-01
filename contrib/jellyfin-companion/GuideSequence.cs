namespace Jellyfin.Plugin.RyokanCompanion;

// Extend a guide at its ends only. An out-of-order storage
// slot needs independent evidence from the previous registration.
internal static class GuideSequence
{
    private static (int From, int To)[] Links(IEnumerable<GuideRelease> releases)
    {
        // A prequel and a sequel may describe the same edge. Count even
        // unavailable competitors before deciding whether a step is unique.
        return releases.Where(r => r.RelatedTo.HasValue
                && r.Relation is ReleaseRelation.Prequel or ReleaseRelation.Sequel)
            .Select(r => r.Relation == ReleaseRelation.Prequel
                ? (From: r.AniListId, To: r.RelatedTo!.Value)
                : (From: r.RelatedTo!.Value, To: r.AniListId)).Distinct().ToArray();
    }

    // Use the same evidence for native playback and for correcting stale
    // Jellyfin sort order. Existing migrated extras have no numbered shelf.
    internal static bool MatchesShelf(NativeRegistration group, FranchiseGuide guide) =>
        group.Layout.Seasons.Where(s => group.Features?.Any(f => f.ReleaseId == s.AniListId) != true)
            .OrderBy(s => s.Number).Select(s => s.AniListId).SequenceEqual(guide.Route.Select(r => r.AniListId))
        || CuratedContinuation(group) is not null;

    // The reviewed prefix may deliberately jump between editions or stories.
    // Never reinterpret it. Only append local, numbered shelves that agree
    // with the catalog order and a unique direct sequel at every new step.
    internal static GuideRelease[]? CuratedContinuation(NativeRegistration group, Func<int, bool>? visible = null)
    {
        if (group.Guide is not { CuratedReleaseOrder: true, RouteLabel: "First watch", Route.Count: > 0,
                ReleaseOrder: not null, ParentFranchiseId: null } guide
            || guide.PlaybackStorylines is { Length: > 0 } || group.Features is { Length: > 0 }
            || group.GapFills is { Length: > 0 } || group.Layout.Seasons.Length <= guide.Route.Count)
            return null;
        try { guide.Validate(); }
        catch (InvalidDataException) { return null; }

        var seasons = group.Layout.Seasons.OrderBy(s => s.Number).ToArray();
        var ids = seasons.Select(s => s.AniListId).ToHashSet();
        var releases = guide.Releases.ToArray();
        var local = releases.Where(r => ids.Contains(r.AniListId)).ToArray();
        if (local.Length != seasons.Length || !local.Take(guide.Route.Count).SequenceEqual(guide.Route)
            || seasons.DistinctBy(s => s.SourceFolder).Count() != seasons.Length) return null;

        var links = Links(releases);
        var before = links.ToLookup(e => e.To, e => e.From);
        var after = links.ToLookup(e => e.From, e => e.To);
        var branches = guide.OptionalBranches.SelectMany(b => b.Releases).Select(r => r.AniListId).ToHashSet();
        for (var i = 0; i < local.Length; i++)
        {
            var r = local[i];
            var id = r.AniListId;
            var season = seasons[i];
            if (season.AniListId != id || season.IsSpecials || season.Number <= 0
                || (i > 0 && season.Number == seasons[i - 1].Number) || season.Videos.Length == 0
                || r.Optional || r.SpecialSource is not null || visible?.Invoke(id) == false
                || r.SourceProviderId != id || r.Alias != Path.GetFileName(season.SourceFolder)
                || (r.Episodes is null && r.Format != ReleaseFormat.Movie)
                || season.Videos.Any(v => v.SpecialAniListId.HasValue || v.Number <= 0 || v.End < v.Number
                    || (v.End ?? v.Number) > (r.Episodes ?? 1))) return null;

            if (i < guide.Route.Count) continue;
            var previous = local[i - 1].AniListId;
            if (r.Relation != ReleaseRelation.Sequel || r.RelatedTo != previous || branches.Contains(id)
                || !after[previous].SequenceEqual([id]) || !before[id].SequenceEqual([previous])
                || releases.Any(peer => peer.Relation == ReleaseRelation.Alternate && peer.RelatedTo == id)) return null;
        }

        // Even a release outside the library can close a loop back into
        // the shelf. Only the last local step can still have other links.
        var pending = new Stack<int>(after[local[^1].AniListId]);
        var seen = new HashSet<int>();
        while (pending.TryPop(out var next))
        {
            if (ids.Contains(next)) return null;
            if (seen.Add(next))
                foreach (var child in after[next]) pending.Push(child);
        }
        return local;
    }

    // Only project a recovered sequence onto native playback if every local
    // release belongs to the same unambiguous chain. Preserve future steps
    // beyond the local prefix and the relative order of the older slots.
    internal static GuideRelease[]? Recovered(NativeRegistration group, Func<int, bool>? visible = null)
    {
        if (group.GapFills is not { Length: > 0 } fills || group.Guide is not { } guide
            || group.Features is { Length: > 0 }) return null;
        try { guide.Validate(); }
        catch (InvalidDataException) { return null; }
        var seasons = group.Layout.Seasons;
        if (seasons.Any(s => s.IsSpecials || s.Number <= 0 || s.Videos.Length == 0)
            || seasons.DistinctBy(s => s.AniListId).Count() != seasons.Length
            || seasons.DistinctBy(s => s.Number).Count() != seasons.Length
            || seasons.DistinctBy(s => s.SourceFolder).Count() != seasons.Length) return null;
        var byRelease = seasons.ToDictionary(s => s.AniListId);
        var slots = seasons.ToDictionary(s => s.AniListId, s => s.Number);
        var releases = guide.Releases.ToDictionary(r => r.AniListId);
        var route = Extend(guide, slots, releases, visible, checkGapFill: true);
        if (route is null || route.Length < slots.Count)
            return null;
        var previous = 0;
        var recovered = false;
        for (var i = 0; i < seasons.Length; i++)
        {
            var r = route[i];
            if (!byRelease.TryGetValue(r.AniListId, out var season)
                || r.Alias != Path.GetFileName(season.SourceFolder) || r.SourceProviderId != r.AniListId
                || r.Episodes is null && r.Format != ReleaseFormat.Movie
                || season.Videos.Any(v => (v.End ?? v.Number) > (r.Episodes ?? 1))) return null;
            if (i + 1 < seasons.Length && fills.Any(fill => fill.Matches(route, i)))
            {
                recovered = true;
                continue;
            }
            if (season.Number <= previous) return null;
            previous = season.Number;
        }
        return recovered ? route : null;
    }

    internal static GuideRelease[]? Extend(FranchiseGuide guide, IReadOnlyDictionary<int, int> slots,
        IReadOnlyDictionary<int, GuideRelease> releases, Func<int, bool>? visible, bool checkGapFill = false)
    {
        var route = guide.Route;
        if (route.Count == 0 || guide.RouteLabel != "Release order" || guide.CuratedReleaseOrder
            || guide.ParentFranchiseId is not null || guide.PlaybackStorylines is { Length: > 0 }
            || guide.MetadataReleaseIds is null || !guide.FranchiseId.StartsWith("ryokan:", StringComparison.Ordinal)
            || !route.Any(r => slots.ContainsKey(r.AniListId))) return null;

        var edges = Links(releases.Values);
        var before = edges.ToLookup(e => e.To, e => e.From);
        var after = edges.ToLookup(e => e.From, e => e.To);
        var alternatives = releases.Values.Where(r => r.Relation == ReleaseRelation.Alternate && r.RelatedTo.HasValue)
            .ToLookup(r => r.RelatedTo!.Value);
        bool Linked(int a, int b) => after[a].SequenceEqual([b]) && before[b].SequenceEqual([a]);
        bool Tracked(GuideRelease r) => r.SourceProviderId == r.AniListId && r.Alias is not null;

        bool Eligible(GuideRelease r)
        {
            var id = r.AniListId;
            if (r.Optional || r.SpecialSource is not null || slots.ContainsKey(id) && visible?.Invoke(id) == false
                || r.Format is not (ReleaseFormat.Tv or ReleaseFormat.Ona or ReleaseFormat.Movie or ReleaseFormat.Ova)
                || (r.SourceProviderId.HasValue || r.Alias is not null || slots.ContainsKey(id)) && !Tracked(r)
                || alternatives[id].Any(peer => peer.SourceProviderId.HasValue || slots.ContainsKey(peer.AniListId))) return false;
            if (r.Relation is ReleaseRelation.Main or ReleaseRelation.Sequel or ReleaseRelation.Prequel) return true;

            // A film and a TV edit can represent the same arc. Only take
            // the registered edition when both neighbours name it directly.
            return r.Relation == ReleaseRelation.Alternate && slots.ContainsKey(id)
                && r.RelatedTo is int other && releases[other] is
                    { Relation: ReleaseRelation.Alternate, RelatedTo: var back, SourceProviderId: null, Alias: null }
                && back == id && !slots.ContainsKey(other)
                && alternatives[id].Count() == 1 && alternatives[other].Count() == 1
                && !before[other].Any() && !after[other].Any()
                && before[id].ToArray() is [var prior] && slots.ContainsKey(prior)
                && after[id].ToArray() is [var next] && slots.ContainsKey(next);
        }

        if (route.Any(r => !Eligible(r))) return null;
        for (var i = 1; i < route.Count; i++)
            if (!Linked(route[i - 1].AniListId, route[i].AniListId)) return null;

        var seen = route.Select(r => r.AniListId).ToHashSet();
        List<GuideRelease>? Walk(int anchor, ILookup<int, int> forward, ILookup<int, int> reverse)
        {
            var path = new List<GuideRelease>();
            var length = 0;
            while (forward[anchor].Any())
            {
                // Discard the whole inference at a fork. A second path may
                // join the opposite end of the guide and close a cycle.
                if (forward[anchor].ToArray() is not [var id] || !reverse[id].SequenceEqual([anchor])
                    || !seen.Add(id)) return null;
                var release = releases[id];
                if (!Eligible(release)) break;
                path.Add(release);
                // Keep missing links between anchors. An untracked chain
                // beyond the last followed release is not a new watch list.
                if (Tracked(release)) length = path.Count;
                anchor = id;
            }
            return path.GetRange(0, length);
        }

        var prefix = Walk(route[0].AniListId, before, after);
        var suffix = Walk(route[^1].AniListId, after, before);
        if (prefix is null || suffix is null || (!checkGapFill && prefix.Count + suffix.Count == 0)) return null;
        prefix.Reverse();
        var extended = prefix.Concat(route).Concat(suffix).ToArray();
        if (extended[0].Relation == ReleaseRelation.Alternate || extended[^1].Relation == ReleaseRelation.Alternate)
            return null;
        var local = extended.Where(r => slots.ContainsKey(r.AniListId)).Select(r => slots[r.AniListId]).ToArray();
        return local.Length >= 2 && (checkGapFill || local.SequenceEqual(local.Order())) ? extended : null;
    }
}
