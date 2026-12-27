using System.Globalization;
using System.Security.Cryptography;
using System.Text.Json;
using System.Xml;
using System.Xml.Linq;
using MediaBrowser.Controller.Entities.TV;

namespace Jellyfin.Plugin.RyokanCompanion;

// The group keeps its own title and stable Ryokan identity. Its presentation
// source can change independently as earlier releases arrive.
internal sealed record FranchiseMetadata(string Provider, string Value, string? OriginalTitle, string? Plot,
    int? Year, float? Rating, string[] Genres)
{
    internal static XElement? Parse(string text)
    {
        using var reader = XmlReader.Create(new StringReader(text), new XmlReaderSettings
        {
            DtdProcessing = DtdProcessing.Prohibit,
            MaxCharactersInDocument = 65536
        });
        var root = XDocument.Load(reader).Root;
        return root?.Name == "tvshow" && !root.Elements().Any(e =>
            e.Name.LocalName.ToLowerInvariant() is "lockdata" or "lockedfields") ? root : null;
    }

    internal static bool Owned(XElement root, string id)
    {
        var ids = root.Elements("uniqueid").ToArray();
        var franchise = ids.Where(e => (string?)e.Attribute("type") == "RyokanFranchise").ToArray();
        return franchise is [{ HasElements: false } key] && key.Value == id
            && ids.Length <= 2 && ids.All(e => e == key || (!e.HasElements
                && (string?)e.Attribute("type") is "AniList" or "MyAnimeList"
                && long.TryParse(e.Value, NumberStyles.None, CultureInfo.InvariantCulture, out var number) && number > 0));
    }

    internal static FranchiseMetadata? Read(FranchiseGuide guide, int releaseId, string folder)
    {
        var owner = guide.Releases.Single(r => r.AniListId == releaseId);
        if (owner.SourceProviderId != releaseId || owner.Alias != Path.GetFileName(folder)) return null;
        var path = new FileInfo(Path.Combine(folder, "tvshow.nfo"));
        if (!path.Exists || path.LinkTarget is not null || path.Length is 0 or > 65536) return null;
        XElement? source;
        try { source = Parse(File.ReadAllText(path.FullName)); }
        catch (XmlException) { return null; }
        var provider = releaseId > 0 ? "AniList" : "MyAnimeList";
        var value = Math.Abs((long)releaseId).ToString(CultureInfo.InvariantCulture);
        if (source is null || source.Elements("uniqueid").Where(e =>
            provider.Equals((string?)e.Attribute("type"), StringComparison.OrdinalIgnoreCase)).ToArray()
            is not [var id] || id.HasElements || id.Value != value) return null;

        string? Field(string key) => source.Elements(key).ToArray() is [{ HasElements: false } field]
            && !string.IsNullOrWhiteSpace(field.Value) ? field.Value.Trim() : null;
        // A release may only have a year. Ryokan's January 1 placeholder is not an air date.
        int? year = int.TryParse(Field("year"), NumberStyles.None, CultureInfo.InvariantCulture, out var y)
            && y is >= 1888 and <= 9999 ? y : null;
        float? rating = float.TryParse(Field("rating"), NumberStyles.AllowDecimalPoint, CultureInfo.InvariantCulture,
            out var r) && r is >= 0 and <= 10 ? r : null;
        return new(provider, value, Field("originaltitle"), Field("plot"), year, rating,
            source.Elements("genre").Where(e => !e.HasElements).Select(e => e.Value.Trim())
                .Where(g => g.Length > 0).Distinct(StringComparer.OrdinalIgnoreCase).ToArray());
    }

    // Older release NFOs can contain only the original title and year.
    // Include native fallbacks in the receipt for the fields we actually wrote.
    internal FranchiseMetadata WithLocalDetails(string? overview, string[] genres) => this with
    {
        Plot = Plot ?? (string.IsNullOrWhiteSpace(overview) ? null : overview),
        Genres = Genres.Length == 0 ? genres : Genres
    };

    // Keep a receipt for the exact generated fields. Source ratings and plots
    // can change independently of the already indexed group.
    internal string Stamp() => Convert.ToHexString(SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(this)));

    internal static FranchiseMetadata Indexed(Series series, string provider, string value) =>
        new(provider, value, string.IsNullOrEmpty(series.OriginalTitle) ? null : series.OriginalTitle,
            string.IsNullOrEmpty(series.Overview) ? null : series.Overview,
            series.ProductionYear, series.CommunityRating, series.Genres);

    internal bool Matches(XElement series)
    {
        var expected = new XElement("tvshow");
        WriteFields(expected, true);
        return new[] { "originaltitle", "plot", "year", "rating", "genre" }.All(key =>
            series.Elements(key).All(e => !e.HasElements && !e.HasAttributes)
            && series.Elements(key).Select(e => e.Value).Where(v => v.Length != 0)
                .SequenceEqual(expected.Elements(key).Select(e => e.Value)));
    }

    internal bool Apply(XElement series, string? previous = null)
    {
        var binding = series.Elements("uniqueid").SingleOrDefault(e => (string?)e.Attribute("type") == Provider);
        if (binding is null)
        {
            binding = new XElement("uniqueid", new XAttribute("type", Provider),
                new XAttribute("ryokanSource", Stamp()),
                previous is not null ? new XAttribute("ryokanPrevious", previous) : null, Value);
            series.Add(binding);
            return WriteFields(series, true);
        }
        var changed = WriteFields(series, false);
        if (previous is null && binding.Attribute("ryokanPrevious") is { } receipt)
        {
            // The index has caught up. A subsequent user edit is not a retry.
            receipt.Remove();
            changed = true;
        }
        if (changed && binding.Attribute("ryokanSource") is { } stamp && Matches(series))
            stamp.Value = Stamp();
        return changed;
    }

    private bool WriteFields(XElement series, bool first)
    {
        var changed = first;
        // A later metadata sync can enrich a minimal NFO. Fill missing values
        // without continually overwriting edits to an already bound series.
        void Set(string key, object? value)
        {
            if (value is null || (!first && !string.IsNullOrWhiteSpace(series.Element(key)?.Value))) return;
            series.SetElementValue(key, value);
            changed = true;
        }
        Set("originaltitle", OriginalTitle);
        Set("year", Year);
        Set("rating", Rating);
        Set("plot", Plot);
        if (UseGenres(series.Elements("genre").Select(g => g.Value).ToArray(), first))
        {
            series.Elements("genre").Remove();
            series.Add(Genres.Select(g => new XElement("genre", g)));
            changed = true;
        }
        return changed;
    }

    internal bool UseGenres(string[] current, bool first) => Genres.Length > 0 && !Genres.SequenceEqual(current)
        && (current.Length == 0 || (Genres is not ["Animation"] && (first || current is ["Animation"])));
}
