using System.Security.Cryptography;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Model.Entities;
using SkiaSharp;

namespace Jellyfin.Plugin.RyokanCompanion;

// The source is an identity-checked Ryokan release directory. Never resolve
// arbitrary paths or network URLs supplied by a metadata field.
internal static class FranchiseArtwork
{
    private static readonly string[] Extensions = [".jpg", ".jpeg", ".png", ".webp"];

    internal static List<ItemImageInfo> Supply(string destination, string folder, BaseItem owner, Series? series = null)
    {
        var added = new List<ItemImageInfo>();
        foreach (var type in new[] { ImageType.Primary, ImageType.Backdrop })
        {
            // Uploaded and provider artwork share the same metadata directory.
            // Even a temporarily offline custom image is still an explicit choice.
            if (series?.HasImage(type) == true) continue;
            var primary = type == ImageType.Primary;
            string[] names = primary ? ["poster", "folder"] : ["backdrop", "fanart", "banner"];
            var source = names.SelectMany(name => Extensions.Select(ext => Path.Combine(folder, name + ext)))
                .FirstOrDefault(File.Exists);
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

    private static bool Valid(string path)
    {
        using var stream = File.OpenRead(path);
        using var codec = SKCodec.Create(stream);
        return codec is not null && codec.Info.Width > 0 && codec.Info.Height > 0
            && (long)codec.Info.Width * codec.Info.Height <= 16000000;
    }
}
