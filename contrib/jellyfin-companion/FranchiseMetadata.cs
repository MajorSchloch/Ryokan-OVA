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

    internal static FranchiseMetadata? Read(FranchiseGuide guide, int releaseId, string folder, Action? identityConflict = null)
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
        if (source is null) return null;
        var ids = source.Elements("uniqueid").Where(e =>
            provider.Equals((string?)e.Attribute("type"), StringComparison.OrdinalIgnoreCase)).ToArray();
        if (ids is not [{ HasElements: false } id] || id.Value != value)
        {
            if (ids.Any(e => !e.HasElements && e.Value != value
                && long.TryParse(e.Value, NumberStyles.None, CultureInfo.InvariantCulture, out var n) && n > 0))
                identityConflict?.Invoke();
            return null;
        }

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

    internal FranchiseMetadata WithSynopsis(string? overview) => this with
    {
        Plot = Plot ?? (string.IsNullOrWhiteSpace(overview) ? null : overview)
    };

    // Keep a receipt for the exact generated fields. Source ratings and plots
    // can change independently of the already indexed group.
    internal string Stamp() => Convert.ToHexString(SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(this)));

    internal static FranchiseMetadata Indexed(Series series, string provider, string value) =>
        new(provider, value, string.IsNullOrEmpty(series.OriginalTitle) ? null : series.OriginalTitle,
            string.IsNullOrEmpty(series.Overview) ? null : series.Overview,
            series.ProductionYear, series.CommunityRating, series.Genres);

    internal static FranchiseMetadata? Stored(XElement series, string provider, string value)
    {
        foreach (var name in new[] { "originaltitle", "plot", "year", "rating", "genre" })
            if (series.Elements(name).Any(e => e.HasElements || e.HasAttributes)
                || (name != "genre" && series.Elements(name).Skip(1).Any())) return null;
        string? Field(string key) => series.Element(key)?.Value is { Length: > 0 } text ? text : null;
        int? year = null;
        float? rating = null;
        if (Field("year") is { } y)
        {
            if (!int.TryParse(y, NumberStyles.None, CultureInfo.InvariantCulture, out var n)) return null;
            year = n;
        }
        if (Field("rating") is { } score)
        {
            if (!float.TryParse(score, NumberStyles.AllowDecimalPoint, CultureInfo.InvariantCulture, out var n)
                || !float.IsFinite(n)) return null;
            rating = n;
        }
        return new(provider, value, Field("originaltitle"), Field("plot"), year, rating,
            series.Elements("genre").Select(g => g.Value).Where(g => !string.IsNullOrWhiteSpace(g)).ToArray());
    }

    internal void UpdateFields(XElement series, FranchiseMetadata file)
    {
        if (OriginalTitle != file.OriginalTitle) series.SetElementValue("originaltitle", OriginalTitle);
        if (Plot != file.Plot) series.SetElementValue("plot", Plot);
        if (Year != file.Year) series.SetElementValue("year", Year);
        if (Rating != file.Rating) series.SetElementValue("rating", Rating);
        if (!Genres.SequenceEqual(file.Genres))
        {
            series.Elements("genre").Remove();
            series.Add(Genres.Select(g => new XElement("genre", g)));
        }
    }

    // A freshly staged view may already contain the original local overview and genres.
    internal void Apply(XElement series)
    {
        var file = Stored(series, Provider, Value) ?? throw new InvalidDataException("Invalid staged series metadata.");
        var initial = WithSynopsis(file.Plot) with
        {
            Genres = file.Genres.Union(Genres, StringComparer.OrdinalIgnoreCase).ToArray()
        };
        var fields = FranchiseFields.From(initial) with
        {
            Extra = file.Genres.Except(Genres, StringComparer.OrdinalIgnoreCase).ToArray()
        };
        initial.UpdateFields(series, file);
        series.Add(new XElement("uniqueid", new XAttribute("type", Provider),
            new XAttribute("ryokanSource", initial.Stamp()),
            new XAttribute("ryokanFields", JsonSerializer.Serialize(fields)), Value));
    }
}
