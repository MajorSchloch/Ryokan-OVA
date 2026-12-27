using System.Globalization;
using System.Xml;
using System.Xml.Linq;

namespace Jellyfin.Plugin.RyokanCompanion;

// The group keeps its own title and stable Ryokan identity. Only the catalog's
// local owner can supply a second identity, never the first season by position.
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

    internal static FranchiseMetadata? Read(FranchiseGuide guide, string folder)
    {
        var owner = guide.Releases.Single(r => r.AniListId == guide.Owner);
        if (owner.SourceProviderId != guide.Owner || owner.Alias != Path.GetFileName(folder)) return null;
        var path = new FileInfo(Path.Combine(folder, "tvshow.nfo"));
        if (!path.Exists || path.LinkTarget is not null || path.Length is 0 or > 65536) return null;
        XElement? source;
        try { source = Parse(File.ReadAllText(path.FullName)); }
        catch (XmlException) { return null; }
        var provider = guide.Owner > 0 ? "AniList" : "MyAnimeList";
        var value = Math.Abs((long)guide.Owner).ToString(CultureInfo.InvariantCulture);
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

    internal bool Apply(XElement series)
    {
        var first = !series.Elements("uniqueid").Any(e => (string?)e.Attribute("type") == Provider);
        var changed = first;
        if (first)
            series.Add(new XElement("uniqueid", new XAttribute("type", Provider), Value));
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
