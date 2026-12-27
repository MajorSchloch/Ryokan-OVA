using System.Security.Cryptography;
using System.Text.Json;
using System.Xml.Linq;
using MediaBrowser.Model.Entities;

namespace Jellyfin.Plugin.RyokanCompanion;

// A hash of the whole NFO cannot distinguish a changed synopsis from a changed year.
// Keep the last common value per field and remember which values belong to the user.
// The receipt contains no plot text, paths or playback data.
internal sealed record FranchiseFields(string OriginalTitle, string Plot, string Year, string Rating,
    string[] Genres, string[] Extra, string[] Excluded, string[] Local, string[] Held)
{
    internal static string Hash<T>(T value) => Convert.ToHexString(SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(value)));

    internal static FranchiseFields From(FranchiseMetadata data) =>
        new(Hash(data.OriginalTitle), Hash(data.Plot), Hash(data.Year), Hash(data.Rating), data.Genres, [], [], [], []);

    internal static FranchiseFields Read(XAttribute attribute)
    {
        var fields = JsonSerializer.Deserialize<FranchiseFields>(attribute.Value);
        if (fields is not { OriginalTitle.Length: 64, Plot.Length: 64, Year.Length: 64, Rating.Length: 64,
            Genres: not null, Extra: not null, Excluded: not null, Local: not null, Held: not null }
            || fields.Genres.Concat(fields.Extra).Concat(fields.Excluded).Any(string.IsNullOrWhiteSpace)
            || new[] { fields.OriginalTitle, fields.Plot, fields.Year, fields.Rating }.Any(s => !s.All(Uri.IsHexDigit)))
            throw new InvalidDataException("Invalid field receipt.");
        return fields;
    }
}

internal sealed record FranchiseReconciliation(FranchiseMetadata Sidecar, FranchiseFields Fields,
    string[] Conflicts)
{
    internal const string Original = "Original title", Plot = "Synopsis", Year = "Year", Rating = "Rating", Genres = "Genres";
    private static readonly StringComparer GenreNames = StringComparer.OrdinalIgnoreCase;

    // The sidecar was committed first. Only advance values that still match
    // the old index. An edit during downtime participates in the normal merge.
    internal static FranchiseMetadata Resume(FranchiseFields before, FranchiseFields fields,
        FranchiseMetadata file, FranchiseMetadata live)
    {
        T Replay<T>(string field, string old, T current, T committed) =>
            !fields.Held.Contains(field) && FranchiseFields.Hash(current) == old ? committed : current;
        var genres = live.Genres;
        if (!fields.Held.Contains(Genres))
        {
            var added = genres.Except(before.Genres, GenreNames);
            var removed = before.Genres.Except(genres, GenreNames);
            genres = file.Genres.Union(added, GenreNames).Except(removed, GenreNames).ToArray();
        }
        return file with
        {
            OriginalTitle = Replay(Original, before.OriginalTitle, live.OriginalTitle, file.OriginalTitle),
            Plot = Replay(Plot, before.Plot, live.Plot, file.Plot),
            Year = Replay(Year, before.Year, live.Year, file.Year),
            Rating = Replay(Rating, before.Rating, live.Rating, file.Rating),
            Genres = genres
        };
    }

    // A held field can legitimately have different values on disk and in
    // Jellyfin. Never let a sidecar retry copy one over the other.
    internal FranchiseMetadata ForIndex(FranchiseMetadata live) => Sidecar with
    {
        OriginalTitle = Fields.Held.Contains(Original) ? live.OriginalTitle : Sidecar.OriginalTitle,
        Plot = Fields.Held.Contains(Plot) ? live.Plot : Sidecar.Plot,
        Year = Fields.Held.Contains(Year) ? live.Year : Sidecar.Year,
        Rating = Fields.Held.Contains(Rating) ? live.Rating : Sidecar.Rating,
        Genres = Fields.Held.Contains(Genres) ? live.Genres : Sidecar.Genres
    };

    // Older unbound groups have no generated-field receipt. Fill gaps but
    // never claim a value different from the verified source as our own.
    internal static FranchiseReconciliation Initial(FranchiseMetadata file, FranchiseMetadata live,
        FranchiseMetadata source, FranchiseMetadata? previous, MetadataField[] locks)
    {
        // A wrong provider ID alone cannot prove that a value was generated.
        // Discard only details traceable to that other indexed season.
        if (previous is not null) live = live with
        {
            OriginalTitle = live.OriginalTitle == previous.OriginalTitle ? null : live.OriginalTitle,
            Plot = live.Plot == previous.Plot ? null : live.Plot,
            Year = live.Year == previous.Year ? null : live.Year,
            Rating = live.Rating == previous.Rating ? null : live.Rating
        };
        var common = source with
        {
            OriginalTitle = file.OriginalTitle is null || live.OriginalTitle is null ? null : source.OriginalTitle,
            Plot = file.Plot is null || live.Plot is null ? null : source.Plot,
            Year = file.Year is null || live.Year is null ? null : source.Year,
            Rating = file.Rating is null || live.Rating is null ? null : source.Rating,
            Genres = source.Genres.Intersect(file.Genres, GenreNames).Intersect(live.Genres, GenreNames).ToArray()
        };
        return Plan(FranchiseFields.From(common), file, live, source, locks, initial: true);
    }

    internal static FranchiseReconciliation Plan(FranchiseFields prior, FranchiseMetadata file, FranchiseMetadata live,
        FranchiseMetadata source, MetadataField[] locks, bool initial = false)
    {
        var local = new List<string>();
        var conflicts = new List<string>();
        var held = new List<string>();
        var switching = file.Value != source.Value;

        T Merge<T>(string field, string baseline, T disk, T indexed, T incoming, bool locked = false)
        {
            if (locked)
            {
                held.Add(field);
                return disk;
            }
            var diskChanged = FranchiseFields.Hash(disk) != baseline;
            var indexChanged = FranchiseFields.Hash(indexed) != baseline;
            if (diskChanged && indexChanged && !Equals(disk, indexed))
            {
                conflicts.Add(field);
                held.Add(field);
                return disk;
            }
            if (diskChanged || indexChanged || prior.Local.Contains(field))
            {
                var result = indexChanged ? indexed : disk;
                if (!initial || !Equals(result, incoming)) local.Add(field);
                return result;
            }
            // A missing value on a new release must not leave the previous
            // release's rating or description attached to it.
            return incoming is null && !switching ? disk : incoming;
        }

        var genres = file.Genres;
        var extras = prior.Extra;
        var excluded = prior.Excluded;
        if (locks.Contains(MetadataField.Genres)) held.Add(Genres);
        else
        {
            // Carry extra genres across subsequent switches without ever
            // classifying them as generated. Respect explicit removals too.
            var removed = prior.Genres.Except(file.Genres.Intersect(live.Genres, GenreNames), GenreNames);
            var added = live.Genres.Union(file.Genres, GenreNames).Except(prior.Genres, GenreNames).ToArray();
            excluded = excluded.Union(removed, GenreNames).Except(added, GenreNames).ToArray();
            extras = extras.Union(added, GenreNames).Except(excluded, GenreNames).ToArray();
            var sparse = source.Genres is [] or ["Animation"];
            var desired = sparse && prior.Genres.Length > 0 ? prior.Genres : source.Genres;
            var all = desired.Union(extras, GenreNames).Except(excluded, GenreNames).ToHashSet(GenreNames);
            genres = live.Genres.Concat(file.Genres).Concat(desired).Where(all.Contains).Distinct(GenreNames).ToArray();
            if (extras.Length > 0) local.Add("Additional genres");
            if (excluded.Length > 0) local.Add("Removed genres");
        }

        var merged = source with
        {
            OriginalTitle = Merge(Original, prior.OriginalTitle, file.OriginalTitle, live.OriginalTitle, source.OriginalTitle,
                locks.Contains(MetadataField.Name)),
            Plot = Merge(Plot, prior.Plot, file.Plot, live.Plot, source.Plot, locks.Contains(MetadataField.Overview)),
            Year = Merge(Year, prior.Year, file.Year, live.Year, source.Year),
            Rating = Merge(Rating, prior.Rating, file.Rating, live.Rating, source.Rating),
            Genres = genres
        };
        var next = prior with
        {
            OriginalTitle = held.Contains(Original) ? prior.OriginalTitle : FranchiseFields.Hash(merged.OriginalTitle),
            Plot = held.Contains(Plot) ? prior.Plot : FranchiseFields.Hash(merged.Plot),
            Year = held.Contains(Year) ? prior.Year : FranchiseFields.Hash(merged.Year),
            Rating = held.Contains(Rating) ? prior.Rating : FranchiseFields.Hash(merged.Rating),
            Genres = held.Contains(Genres) ? prior.Genres : genres,
            Extra = extras, Excluded = excluded,
            Local = local.Union(prior.Local.Intersect(held)).Order().ToArray(),
            Held = held.ToArray()
        };
        return new(merged, next, conflicts.ToArray());
    }
}
