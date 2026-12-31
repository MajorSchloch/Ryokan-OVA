using System.Security.Cryptography;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Entities;
using Microsoft.Extensions.Caching.Memory;
using SkiaSharp;

namespace Jellyfin.Plugin.RyokanCompanion;

// The source is an identity-checked Ryokan release directory. Never resolve
// arbitrary paths or network URLs supplied by a metadata field.
internal static class FranchiseArtwork
{
    private static readonly string[] Extensions = [".jpg", ".jpeg", ".png", ".webp"];

    internal static List<ItemImageInfo> Supply(string destination, string folder, BaseItem owner, Series? series = null,
        IEnumerable<string>? backdropSources = null)
    {
        var added = new List<ItemImageInfo>();
        foreach (var type in new[] { ImageType.Primary, ImageType.Backdrop })
        {
            // Uploaded and provider artwork share the same metadata directory.
            // Even a temporarily offline custom image is still an explicit choice.
            if (series?.HasImage(type) == true) continue;
            var primary = type == ImageType.Primary;
            string[] names = primary ? ["poster", "folder"] : ["backdrop", "fanart", "banner"];
            IEnumerable<string> folders = primary ? [folder] : new[] { folder }.Concat(backdropSources ?? []);
            var source = folders.SelectMany(dir => names.SelectMany(name =>
                Extensions.Select(ext => Path.Combine(dir, name + ext)))).FirstOrDefault(Valid);
            if (primary && source is null)
                source = SeasonPosters.Original(owner.GetImagePath(ImageType.Primary));
            if (source is null || !Path.IsPathFullyQualified(source)
                || !Extensions.Contains(Path.GetExtension(source), StringComparer.OrdinalIgnoreCase)) continue;
            var file = new FileInfo(source);
            if (!file.Exists || file.LinkTarget is not null || file.Length is 0 or > 32 * 1024 * 1024) continue;

            var target = Path.Combine(destination, (primary ? "folder" : "backdrop") + file.Extension.ToLowerInvariant());
            var local = Directory.EnumerateFileSystemEntries(destination)
                .Where(p => names.Contains(Path.GetFileNameWithoutExtension(p), StringComparer.OrdinalIgnoreCase))
                .ToArray();
            if (local.Length > 0)
            {
                // A prior sync could have stopped between the atomic move and the
                // repository update. Adopt only an identical copy at our exact path.
                if (local.Length != 1 || local[0] != target || new FileInfo(target) is not { Exists: true, LinkTarget: null } saved
                    || saved.Length != file.Length || !Valid(target)) continue;
                using var original = file.OpenRead();
                using var copy = saved.OpenRead();
                if (!SHA256.HashData(original).AsSpan().SequenceEqual(SHA256.HashData(copy))) continue;
            }
            else
            {
                var temp = target + "." + Guid.NewGuid().ToString("N") + ".tmp";
                try
                {
                    File.Copy(source, temp);
                    if (series?.HasImage(type) == true || !Valid(temp)) continue;
                    File.Move(temp, target);
                }
                finally
                {
                    File.Delete(temp);
                }
            }
            if (series?.HasImage(type) != true)
                added.Add(new ItemImageInfo { Type = type, Path = target, DateModified = File.GetLastWriteTimeUtc(target) });
        }
        return added;
    }

    // Resolve only exact episode sidecars. Keep the copy in Companion's cache
    // so deleting an image in Jellyfin can never unlink the source file.
    internal static string? Thumbnail(NativeVideo video)
    {
        var stem = Path.ChangeExtension(video.SourcePath, null);
        var candidates = Extensions.SelectMany(ext => new[] { stem + "-thumb" + ext, stem + ext })
            .Where(File.Exists).Take(2).ToArray();
        return candidates is [var path] && new FileInfo(path) is { LinkTarget: null, Length: > 0 and <= 32 * 1024 * 1024 }
            ? path : null;
    }

    private static string ThumbnailFolder(Episode episode) =>
        Path.Combine(Plugin.Instance.PosterCache, episode.Id.ToString("N"));

    internal static bool NeedsThumbnail(Episode episode)
    {
        if (episode.IsLocked) return false;
        if (!episode.HasImage(ImageType.Primary)) return true;
        // A missing user upload is still a choice. Only repair the exact
        // per-episode path we generate, never a Jellyfin metadata directory.
        var current = episode.GetImagePath(ImageType.Primary);
        if (current is null || Path.GetDirectoryName(current) != ThumbnailFolder(episode)
            || !Extensions.Contains(Path.GetExtension(current))
            || Path.GetFileNameWithoutExtension(current) != "thumb"
            || episode.ImageInfos.Count(info => info.Type == ImageType.Primary) != 1
            || new DirectoryInfo(ThumbnailFolder(episode)).LinkTarget is not null) return false;
        return !HealthyCacheFile(current);
    }

    internal static async Task<bool> FillThumbnail(Episode episode, string source, CancellationToken token)
    {
        if (!NeedsThumbnail(episode)) return false;
        var previous = episode.GetImagePath(ImageType.Primary);
        var folder = ThumbnailFolder(episode);
        var image = Path.Combine(folder, "thumb" + Path.GetExtension(source));
        Directory.CreateDirectory(folder);
        if (new DirectoryInfo(folder).LinkTarget is not null || new FileInfo(image).LinkTarget is not null) return false;
        var temp = image + "." + Guid.NewGuid().ToString("N") + ".tmp";
        try
        {
            File.Copy(source, temp);
            if (!Valid(temp) || episode.GetImagePath(ImageType.Primary) != previous || !NeedsThumbnail(episode)) return false;
            File.Move(temp, image, true);
        }
        finally
        {
            File.Delete(temp);
        }

        var before = episode.ImageInfos;
        if (episode.IsLocked || episode.GetImagePath(ImageType.Primary) != previous) return false;
        episode.ImageInfos = [.. before.Where(info => info.Type != ImageType.Primary), new ItemImageInfo
            { Type = ImageType.Primary, Path = image, DateModified = File.GetLastWriteTimeUtc(image) }];
        try
        {
            await episode.UpdateToRepositoryAsync(ItemUpdateType.ImageUpdate, token).ConfigureAwait(false);
            return true;
        }
        catch
        {
            episode.ImageInfos = before;
            throw;
        }
    }

    // Only remember successful decodes of our own generated images. Never
    // use this shortcut to validate a new source or a staged file.
    private static readonly MemoryCache Checked = new(new MemoryCacheOptions { SizeLimit = 4096 });

    internal static bool HealthyCacheFile(string path)
    {
        if (new FileInfo(path) is not { Exists: true, LinkTarget: null } file) return false;
        var stamp = (file.Length, file.LastWriteTimeUtc);
        if (Checked.TryGetValue<(long, DateTime)>(path, out var saved) && stamp == saved) return true;
        if (!Valid(path)) return false;
        Checked.Set(path, stamp, new MemoryCacheEntryOptions().SetSize(1).SetAbsoluteExpiration(TimeSpan.FromDays(1)));
        return true;
    }

    private static bool Valid(string path)
    {
        if (new FileInfo(path) is not { Exists: true, LinkTarget: null, Length: > 0 and <= 32 * 1024 * 1024 }) return false;
        using var stream = File.OpenRead(path);
        using var codec = SKCodec.Create(stream);
        if (codec is null || codec.Info.Width < 1 || codec.Info.Height < 1
            || (long)codec.Info.Width * codec.Info.Height > 16000000) return false;
        using var decoded = new SKBitmap(codec.Info);
        return codec.GetPixels(decoded.Info, decoded.GetPixels()) == SKCodecResult.Success;
    }
}
