using System.Security.Cryptography;
using System.Text;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Controller.Providers;
using MediaBrowser.Model.Entities;
using MediaBrowser.Model.IO;
using MediaBrowser.Model.Tasks;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Logging;
using SkiaSharp;

namespace Jellyfin.Plugin.RyokanCompanion;

/// <summary>Native primary artwork for a release with a saved season mapping.</summary>
public sealed class SeasonPosters(NativeLayoutState state, IFileSystem fileSystem, IServiceProvider services,
    ILogger<SeasonPosters> log)
    : ILocalImageProvider, IHasOrder
{
    private NativeRegistry? refreshed;

    public string Name => "Ryokan season posters";
    public int Order => -1; // Select our derived image before the standard local image provider.
    public bool Supports(BaseItem item) => item is Season && NativeViewBuilder.IsBelow(item.Path, NativeLayoutState.LibraryPath);

    public IEnumerable<LocalImageInfo> GetImages(BaseItem item, IDirectoryService directoryService)
    {
        var image = item is Season season ? Image(season) : null;
        return image is null ? [] : [new LocalImageInfo { FileInfo = image, Type = ImageType.Primary }];
    }

    // A catalog change or a plugin upgrade does not necessarily trigger an image scan.
    internal async Task RefreshRegistered(ILibraryManager library, Func<NativeLayout, bool> playing, CancellationToken token)
    {
        var registry = state.Registry();
        if (ReferenceEquals(refreshed, registry)) return;
        var deferred = false;
        foreach (var entry in registry.Groups)
        {
            if (playing(entry.Layout)) { deferred = true; continue; }
            foreach (var saved in entry.Layout.Seasons)
            {
                token.ThrowIfCancellationRequested();
                if (entry.Features?.Any(f => f.ReleaseId == saved.AniListId) == true) continue;
                var path = saved.Videos.FirstOrDefault()?.TargetPath;
                if (path is null || library.FindByPath(Path.GetDirectoryName(path)!, true) is not Season season) continue;
                var image = Image(season);
                if (image is null || image.FullName == season.GetImagePath(ImageType.Primary)) continue;
                if (playing(entry.Layout)) { deferred = true; break; }
                season.SetImagePath(ImageType.Primary, image);
                await season.UpdateToRepositoryAsync(ItemUpdateType.ImageUpdate, token).ConfigureAwait(false);
            }
        }
        if (!deferred) refreshed = registry; // A playback stop will retry deferred groups.
    }

    internal static string? Original(string? path)
    {
        if (path is null || !NativeViewBuilder.IsBelow(path, Plugin.Instance.PosterCache)) return path;
        // Only accept a receipt from our cache. A copied poster must start from clean artwork.
        var receipt = Path.ChangeExtension(path, ".source");
        if (!File.Exists(receipt) || new FileInfo(receipt).Length > 8192) return null;
        var original = File.ReadAllText(receipt);
        return Path.IsPathFullyQualified(original) && !NativeViewBuilder.IsBelow(original, Plugin.Instance.PosterCache)
            ? original : null;
    }

    private FileSystemMetadata? Image(Season season)
    {
        if (!Supports(season) || Path.GetDirectoryName(season.Path) is not { } seriesPath) return null;
        try
        {
            var current = season.GetImagePath(ImageType.Primary);
            var source = Original(current);
            FileSystemMetadata? Fallback() => NativeViewBuilder.IsBelow(current, Plugin.Instance.PosterCache)
                && File.Exists(source) ? fileSystem.GetFileInfo(source) : null;
            var group = state.Presentation().GetValueOrDefault(seriesPath);
            var saved = group?.Layout.Seasons.FirstOrDefault(s => s.Number == season.IndexNumber && s.Videos.Length > 0
                && Path.GetDirectoryName(s.Videos[0].TargetPath) == season.Path);
            if (group is null || saved is null) return Fallback();
            var guide = group.Guide ?? FranchiseLibrary.ReadGuide();
            if (guide is null || (group.Guide is null && guide.FranchiseId != group.Layout.FranchiseId)) return Fallback();
            var release = SeasonLabels.Identify(guide, group.Layout, saved, season, services.GetRequiredService<ILibraryManager>());
            var label = release is not null ? Label(release) : saved.IsSpecials ? "Special" : null;

            if (!File.Exists(source))
            {
                source = new[] { season.Path, saved.SourceFolder }.SelectMany(folder =>
                    new[] { "poster.jpg", "folder.jpg", "poster.png", "folder.png", "poster.webp", "folder.webp" }
                        .Select(name => Path.Combine(folder, name))).FirstOrDefault(File.Exists);
            }
            if (source is null || !File.Exists(source)) return null;
            if (label is null) return Fallback();
            var file = new FileInfo(source);
            var stamp = Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(
                FormattableString.Invariant($"v2\n{source}\n{file.LastWriteTimeUtc.Ticks}\n{file.Length}\n{label}"))));
            var directory = Path.Combine(Plugin.Instance.PosterCache, season.Id.ToString("N"));
            var image = Path.Combine(directory, stamp + ".jpg");
            if (!File.Exists(image))
            {
                Directory.CreateDirectory(directory);
                if (!Render(file, image, label)) return Fallback();
                // Keep recent renditions for concurrent clients. Only our generated artwork lives here.
                foreach (var prior in Directory.EnumerateFiles(directory, "*.jpg"))
                {
                    if (prior == image || File.GetLastWriteTimeUtc(prior) >= DateTime.UtcNow.AddDays(-1)) continue;
                    File.Delete(prior);
                    File.Delete(Path.ChangeExtension(prior, ".source"));
                }
            }
            return fileSystem.GetFileInfo(image);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or InvalidDataException)
        {
            log.LogDebug(error, "Could not prepare a season poster for {Season}", season.Name);
            return null;
        }
    }

    private static string? Label(GuideRelease release)
    {
        var format = release.Format switch
        {
            ReleaseFormat.Tv => "TV", ReleaseFormat.Ona => "ONA", ReleaseFormat.Ova => "OVA",
            ReleaseFormat.Movie => "Movie", ReleaseFormat.Special => "Special", _ => null,
        };
        return release.Optional ? format is null ? "Optional" : format + " · Optional" : format;
    }

    private static bool Render(FileInfo source, string image, string label)
    {
        if (source.Length is <= 0 or > 32 * 1024 * 1024) return false;
        using var input = source.OpenRead();
        using var codec = SKCodec.Create(input);
        if (codec is null || codec.EncodedOrigin != SKEncodedOrigin.TopLeft
            || codec.Info.Width < 1 || codec.Info.Height < 1 || (long)codec.Info.Width * codec.Info.Height > 16000000) return false;
        using var original = SKBitmap.Decode(codec);
        if (original is null) return false;
        var ratio = Math.Min(1d, 1000d / Math.Max(original.Width, original.Height));
        var width = Math.Max(1, (int)(original.Width * ratio));
        var height = Math.Max(1, (int)(original.Height * ratio));
        using var output = new SKBitmap(width, height);
        using var canvas = new SKCanvas(output);
        canvas.Clear(SKColors.Black);
        using var art = SKImage.FromBitmap(original);
        canvas.DrawImage(art, new SKRect(0, 0, width, height), new SKSamplingOptions(SKFilterMode.Linear));
        using var type = SKTypeface.FromFamilyName("sans-serif", SKFontStyle.Bold);
        using var font = new SKFont(type, Math.Min(width * .081f, height * .09f));
        var requiredWidth = font.MeasureText(label) + font.Size * 1.58f; // Both margins and both insets.
        if (requiredWidth > width) font.Size *= width / requiredWidth;
        using var paint = new SKPaint { IsAntialias = true };
        float pad = font.Size * .44f, edge = font.Size * .35f;
        float top = height - edge - font.Size * 1.65f;
        paint.Color = new SKColor(20, 19, 28, 237);
        canvas.DrawRoundRect(new SKRect(edge, top, edge + font.MeasureText(label) + pad * 2, height - edge),
            pad * .65f, pad * .65f, paint);
        paint.Color = SKColors.White;
        canvas.DrawText(label, edge + pad, top + font.Size * 1.17f, SKTextAlign.Left, font, paint);
        using var bitmap = SKImage.FromBitmap(output);
        using var bytes = bitmap.Encode(SKEncodedImageFormat.Jpeg, 90);
        if (bytes is null) return false;
        var pending = image + "." + Guid.NewGuid().ToString("N");
        try
        {
            using (var file = File.Create(pending)) bytes.SaveTo(file);
            File.WriteAllText(pending + ".source", source.FullName);
            File.Move(pending + ".source", Path.ChangeExtension(image, ".source"), true);
            File.Move(pending, image, true);
        }
        finally
        {
            File.Delete(pending);
            File.Delete(pending + ".source");
        }
        return true;
    }
}


public sealed partial class NativeFranchiseMigration
{
    internal async Task RefreshSeasonPosters(SeasonPosters posters, CancellationToken token)
    {
        if (!await operation.WaitAsync(0, token).ConfigureAwait(false)) return;
        try
        {
            if (File.Exists(StorylineJournal) || File.Exists(WatchChangePath) || File.Exists(MaintenanceJournal)
                || File.Exists(NativeLibraryPlan.ApplyingPath) || File.Exists(NativeLibraryPlan.RollbackPath)
                || tasks.ScheduledTasks.Any(t => t.ScheduledTask.Key == "RefreshLibrary" && t.State != TaskState.Idle)) return;
            await posters.RefreshRegistered(library, PlayingSeries, token).ConfigureAwait(false);
        }
        finally
        {
            operation.Release();
        }
    }
}
