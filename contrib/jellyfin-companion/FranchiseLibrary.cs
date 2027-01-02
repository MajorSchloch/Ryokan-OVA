using Jellyfin.Data.Enums;
using Jellyfin.Database.Implementations.Entities;
using MediaBrowser.Controller.Dto;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed record ReleaseView(string Title, string Format, string? Relation, string? Note, Guid? ItemId, bool Watched,
    int? ReleaseId, bool Optional = false, string? DisplayTitle = null, WatchStep[]? Gaps = null, CounterRoute? AfterSeason = null,
    [property: System.Text.Json.Serialization.JsonIgnore(Condition = System.Text.Json.Serialization.JsonIgnoreCondition.WhenWritingNull)]
    string? Availability = null);
public sealed record BranchView(string Title, IReadOnlyList<ReleaseView> Releases);
public sealed record PlaybackChoice(string Title, string Format, Guid ItemId, long? RuntimeTicks);
public sealed record GuideView(string? RouteLabel, string? RouteNote, IReadOnlyList<ReleaseView> Route,
    IReadOnlyList<BranchView> OptionalBranches, IReadOnlyList<BranchView> Storylines, WatchPlan Playback, string? NativeTvNote,
    PlaybackChoice? NextRelease, IReadOnlyList<PlaybackChoice> OptionalBeforeNext,
    PlaybackChoice? AvailableStart, CounterRoute? AfterSeason);

public sealed partial class FranchiseLibrary(ILibraryManager library, IDtoService dto, NativeLayoutState state)
{
    internal static FranchiseGuide? ReadGuide() =>
        FranchiseGuide.Read(Path.Combine(Plugin.Instance.DataFolderPath, "franchise.json"));

    public GuideView? GetGuide(Guid itemId, User user, bool showOrder = true) =>
        BuildGuide(itemId, user, false, out _, showOrder);

    private GuideView? BuildGuide(Guid itemId, User user, bool summarize, out EpisodeSummary? summary, bool showOrder)
    {
        summary = null;
        if (library.GetItemById(itemId) is not Series series
            || !NativeViewBuilder.IsBelow(series.Path, NativeLayoutState.LibraryPath) || !series.IsVisible(user))
        {
            return null;
        }

        var entry = state.Presentation().GetValueOrDefault(series.Path);
        if (entry is null) return null;
        var layout = entry.Layout;
        var availability = state.Availability.Read(entry);
        var guide = entry.Guide ?? ReadGuide();
        if (guide is null || (entry.Guide is null && layout.FranchiseId != guide.FranchiseId))
        {
            return null;
        }

        var folder = library.GetVirtualFolders().SingleOrDefault(folder => folder.Name == layout.LibraryName);
        if (folder is null || !Guid.TryParse(folder.ItemId, out var libraryId)
            || library.GetItemById(libraryId) is not Folder anime || !anime.IsVisible(user))
        {
            return null;
        }

        var visible = library.GetItemList(new InternalItemsQuery(user)
        {
            ParentId = series.Id, Recursive = true,
            IncludeItemTypes = [BaseItemKind.Season, BaseItemKind.Episode],
            IsVirtualItem = false, DtoOptions = PresentationRegistry.IdentityFields()
        });
        if (!PresentationRegistry.IndexMatches(entry, series.Id, library, visible.OfType<Season>())) return null;
        var byNumber = visible.OfType<Season>().Where(season => season.IndexNumber.HasValue)
            .ToDictionary(season => season.IndexNumber!.Value);
        var assignments = layout.Seasons.Where(season => !season.IsSpecials)
            .ToDictionary(season => season.AniListId, season => season.Number);
        var releases = guide.Releases.ToDictionary(release => release.AniListId);
        var names = new ReleaseNames(guide);
        var titles = releases.ToDictionary(entry => entry.Key, entry => entry.Value.Title);
        var userData = dto.GetBaseItemDtos(visible, new DtoOptions(false)
        {
            EnableImages = false,
            EnableUserData = true
        }, user).ToDictionary(item => item.Id, item => item.UserData);
        var episodes = visible.OfType<Episode>().Where(item => !string.IsNullOrEmpty(item.Path))
            .ToDictionary(item => item.Path, StringComparer.Ordinal);
        var runtimes = episodes.Values.ToDictionary(item => item.Id, item => item.RunTimeTicks);
        var files = new Dictionary<int, IReadOnlyList<WatchFile>>();
        var features = entry.Features ?? [];
        var featureItems = new Dictionary<int, (Guid Id, bool Played)>();
        if (features.Length > 0)
        {
            var extras = series.GetExtras(user).ToDictionary(item => item.Path, StringComparer.Ordinal);
            foreach (var feature in features)
            {
                if (!extras.TryGetValue(feature.ExtraPath, out var extra)) continue;
                var info = dto.GetBaseItemDtos([extra], new DtoOptions(false) { EnableImages = false, EnableUserData = true }, user).Single();
                featureItems.Add(feature.ReleaseId, (info.Id, info.UserData?.Played == true));
                runtimes[info.Id] = extra.RunTimeTicks;
            }
        }
        var specials = new List<(int Parent, WatchFile File)>();
        foreach (var season in layout.Seasons)
        {
            byNumber.TryGetValue(season.Number, out var parent);
            availability.Restrict(season, parent is not null, episodes);
            if (parent is null) continue;
            var found = new List<WatchFile>();
            foreach (var video in season.Videos.OrderBy(video => video.Number))
            {
                if (!episodes.TryGetValue(video.TargetPath, out var item) || item.ParentId != parent.Id
                    || item.IndexNumber != video.Number || (item.IndexNumberEnd ?? video.Number) != (video.End ?? video.Number)
                    || !EpisodeAvailability.Playable(video))
                    continue;
                var data = userData.GetValueOrDefault(item.Id);
                found.Add(new WatchFile(video.Number, video.End ?? video.Number, item.Id, item.Name,
                    data?.Played == true, data?.PlaybackPositionTicks ?? 0, data?.LastPlayedDate, video.SpecialAniListId));
            }
            if (season.IsSpecials) specials.AddRange(found.Select(file => (season.AniListId, file)));
            else files.Add(season.AniListId, found);
        }

        // A Season 0 number is local to its parent. Only use a separate media ID
        // or a declared parent, slot and indexed title. Both sides must be unique.
        var attached = new Dictionary<int, WatchFile>();
        var identified = new HashSet<Guid>();
        foreach (var match in UniqueSpecials(releases.Values, specials))
        {
            identified.Add(match.File.Id);
            if (assignments.ContainsKey(match.AniListId)) continue;
            attached.Add(match.AniListId, match.File);
            files[match.AniListId] = [match.File with { Number = 1, End = 1 }];
        }

        var (route, routeLabel, fills) = DisplayRoute(guide, assignments, releases, entry, id =>
            files.TryGetValue(id, out var found) && found.Count > 0
            && NativeViewBuilder.HasProvider(byNumber[assignments[id]], id));
        string? AbsentReason(GuideRelease release) =>
            showOrder && !assignments.ContainsKey(release.AniListId) && !attached.ContainsKey(release.AniListId)
                && !HasAttachment(entry, release) ? availability.AbsentReason(guide, release)?.Label : null;
        var transitions = showOrder ? SeasonTransitions(entry, guide, route, names, state.Availability.Read(entry),
            series.Id, byNumber, PlayAllEpisodes(series, user), r => featureItems.ContainsKey(r.AniListId)
                && features.Any(f => f.ReleaseId == r.AniListId && File.Exists(f.ExtraPath))) : [];

        // The route, branches and storylines can repeat the same release.
        // Reuse only within this viewer's request. Editorial notes can differ.
        var views = new Dictionary<int, ReleaseView>();
        ReleaseView View(GuideRelease release)
        {
            if (!views.TryGetValue(release.AniListId, out var view))
                views.Add(release.AniListId, view = Describe(release));
            return view.Note == release.Note ? view : view with { Note = release.Note };
        }

        ReleaseView Describe(GuideRelease release)
        {
            if (featureItems.TryGetValue(release.AniListId, out var feature))
                return new ReleaseView(release.Title, FormatLabel(release.Format), RelationLabel(release, titles),
                    release.Note, feature.Id, feature.Played, release.AniListId, release.Optional, names.Title(release));
            var item = assignments.TryGetValue(release.AniListId, out var number) ? byNumber.GetValueOrDefault(number) : null;
            var special = attached.GetValueOrDefault(release.AniListId);
            var gaps = item is null || release.Optional ? [] : WatchRoute.Slots(release, Files(release), availability)
                .Where(slot => slot.Step.ItemId is null && slot.Step.Episode.HasValue)
                .Select(slot => slot.Step).ToArray();
            return new ReleaseView(release.Title, FormatLabel(release.Format), RelationLabel(release, titles),
                release.Note, item?.Id ?? special?.Id,
                item is null ? special?.Played == true : userData.GetValueOrDefault(item.Id)?.Played == true,
                release.AniListId, release.Optional, names.Title(release), gaps, transitions.GetValueOrDefault(release.AniListId),
                AbsentReason(release));
        }

        ReleaseView OrderStep(GuideRelease release, int index)
        {
            var row = View(release);
            // Avoid repeating a long title immediately above or below it.
            if (!guide.CuratedReleaseOrder && guide.MetadataReleaseIds is not null
                && (release.Relation == ReleaseRelation.Sequel && index > 0 && release.RelatedTo == route[index - 1].AniListId
                    || release.Relation == ReleaseRelation.Prequel && index + 1 < route.Count && release.RelatedTo == route[index + 1].AniListId))
                return row with { Relation = null };
            return row;
        }

        BranchView Section(GuideBranch branch) => new(branch.Title, branch.Releases.Select(View).ToArray());

        var inOrder = route.Select(r => r.AniListId).ToHashSet();
        var branches = guide.OptionalBranches.Select(branch => new BranchView(branch.Title,
            branch.Releases.Where(r => !inOrder.Contains(r.AniListId)).Select(View).ToArray()))
            .Where(branch => branch.Releases.Count > 0).ToList();
        var unplaced = specials.Where(s => !identified.Contains(s.File.Id)).Select(s =>
            new ReleaseView(s.File.Name, "Special", titles[s.Parent], "Watch position unknown.",
                s.File.Id, s.File.Played, null)).ToArray();
        if (unplaced.Length > 0) branches.Add(new BranchView("Additional specials", unplaced));
        string? nativeTvNote = null;
        if (NativeWatchOrder.Enrolled(guide.FranchiseId))
        {
            try
            {
                if (!NativeWatchOrder.Desired(guide, entry).SequenceEqual(features) || guide.Route.Any(release =>
                    (files.GetValueOrDefault(release.AniListId) ?? []).Sum(file => file.End - file.Number + 1) != release.Episodes))
                    nativeTvNote = "Jellyfin's native order has a pending update. Use Watch next for the Ryokan route.";
            }
            catch (InvalidOperationException error)
            {
                nativeTvNote = error.Message + " Use Watch next for the Ryokan route.";
            }
        }
        IReadOnlyList<WatchFile> Files(GuideRelease release) => files.GetValueOrDefault(release.AniListId) ?? [];
        PlaybackChoice Choice(GuideRelease release, Guid id) =>
            new(names.Title(release), FormatLabel(release.Format), id, runtimes.GetValueOrDefault(id));

        IEnumerable<PlaybackChoice> OptionalChoices(int nextIndex, WatchStep? step)
        {
            if (nextIndex <= 0 || step is not { Episode: 1, PositionTicks: 0 }) yield break;
            var previous = route[nextIndex - 1];
            var next = route[nextIndex];
            if (Files(next).Any(file => file.Played || file.Position > 0)
                || WatchRoute.Slots(previous, Files(previous), availability).Any(slot => !slot.Played)) yield break;
            foreach (var release in Between(guide, previous, next))
            {
                if (featureItems.TryGetValue(release.AniListId, out var feature))
                {
                    if (!feature.Played) yield return Choice(release, feature.Id);
                    continue;
                }
                var bonus = WatchRoute.For([release], Files, availability);
                if (bonus.Next?.ItemId is Guid bonusId) yield return Choice(release, bonusId);
            }
        }

        var playback = WatchRoute.For(route, Files, availability, AbsentReason, fills);
        var index = playback.Next?.ItemId is Guid id
            ? Array.FindIndex(route.ToArray(), release => Files(release).Any(file => file.Id == id))
            : -1;
        var nextRelease = index >= 0 && playback.Next?.ItemId is Guid nextId ? Choice(route[index], nextId) : null;
        PlaybackChoice? availableStart = null;
        if (playback.LaterStartId is Guid later
            && route.Where(r => Files(r).Any(file => file.Id == later)).ToArray() is [{ Optional: false } laterRelease])
            availableStart = Choice(laterRelease, later);
        if (summarize)
            summary = SeriesSummary(entry, route, byNumber, files, names, episodes, availability);
        return new GuideView(routeLabel, guide.RouteNote,
            route.Select(OrderStep).ToArray(), branches, (guide.Storylines ?? []).Select(Section).ToArray(),
            playback, nativeTvNote, nextRelease, OptionalChoices(index, playback.Next).ToArray(), availableStart,
            index >= 0 ? transitions.GetValueOrDefault(route[index].AniListId) : playback.Next is null
                && route.Count > 0 ? transitions.GetValueOrDefault(route[^1].AniListId) : null);
    }

    internal static (IReadOnlyList<GuideRelease> Route, string? Label, GapFill[]? Fills) DisplayRoute(FranchiseGuide guide,
        IReadOnlyDictionary<int, int> assignments, IReadOnlyDictionary<int, GuideRelease> releases,
        NativeRegistration group, Func<int, bool>? visible = null)
    {
        IReadOnlyList<GuideRelease> route = guide.Route.Count > 0 ? guide.Route : [releases[guide.Owner]];
        if ((assignments.Count == 1 || !route.Any(r => assignments.ContainsKey(r.AniListId)))
            && guide.LocalSeasons(assignments.Keys.Select(id => releases[id])) is { Length: > 0 } local)
            return (local, "In this library", null);
        if (GuideSequence.Recovered(group, visible) is { } recovered)
            return (recovered, "Watch sequence", group.GapFills);
        if ((GuideSequence.CuratedContinuation(group, visible)
            ?? GuideSequence.Extend(guide, assignments, releases, visible)) is { } sequence)
            return (sequence, "Watch sequence", null);
        return (route, guide.Route.Count > 0 ? guide.RouteLabel : "Release order", null);
    }

    // Branch membership and premiere dates alone never establish placement.
    private static IEnumerable<GuideRelease> Between(FranchiseGuide guide, GuideRelease previous, GuideRelease next)
    {
        if (!guide.CuratedReleaseOrder || guide.ReleaseOrder is null) return [];
        var order = guide.Releases.ToArray();
        var first = Array.FindIndex(order, r => r.AniListId == previous.AniListId);
        var last = Array.FindIndex(order, r => r.AniListId == next.AniListId);
        if (first < 0 || last <= first + 1) return [];
        var between = order[(first + 1)..last];
        return between.All(release => release.Optional && !guide.Route.Contains(release)) ? between : [];
    }

    internal static IEnumerable<(int AniListId, WatchFile File)> UniqueSpecials(IEnumerable<GuideRelease> releases,
        IReadOnlyList<(int Parent, WatchFile File)> specials)
    {
        var matches = (from release in releases
                       from special in specials
                       where MatchesSpecial(release, special.Parent, special.File)
                       select (release.AniListId, special.File)).ToArray();
        var byRelease = matches.ToLookup(match => match.AniListId);
        foreach (var group in matches.GroupBy(match => match.File.Id))
        {
            if (group.Count() != 1) continue;
            var match = group.Single();
            if (byRelease[match.AniListId].Count() == 1) yield return match;
        }
    }

    internal static bool MatchesSpecial(GuideRelease release, int parent, WatchFile file)
    {
        if (file.Number != file.End || release.AniListId == parent) return false;
        if (file.SpecialAniListId is int id)
            return release.AniListId == id && (release.Episodes == 1 || release.Format == ReleaseFormat.Movie);
        return release.SpecialSource is { } source && source.ParentId == parent && source.Episode == file.Number
            && string.Equals(source.Title.Trim(), file.Name.Trim(), StringComparison.OrdinalIgnoreCase);
    }

    private static string FormatLabel(ReleaseFormat format) => format switch
    {
        ReleaseFormat.Tv => "TV series",
        ReleaseFormat.Ona => "Online series",
        ReleaseFormat.Ova => "OVA",
        ReleaseFormat.Movie => "Movie",
        ReleaseFormat.Special => "Special",
        _ => "Other"
    };

    private static string? RelationLabel(GuideRelease release, IReadOnlyDictionary<int, string> titles)
    {
        var title = release.RelatedTo is int id ? titles[id] : null;
        return release.Relation switch
        {
            ReleaseRelation.Prequel => title is null ? "Prequel" : $"Prequel to {title}",
            ReleaseRelation.Sequel => title is null ? "Sequel" : $"Sequel to {title}",
            ReleaseRelation.SideStory => title is null ? "Side story" : $"Side story of {title}",
            ReleaseRelation.SpinOff => title is null ? "Spin-off" : $"Spin-off of {title}",
            ReleaseRelation.Recap => title is null ? "Recap" : $"Recap of {title}",
            ReleaseRelation.Compilation => "Compilation",
            ReleaseRelation.Alternate => title is null ? "Alternate version" : $"Alternate version of {title}",
            ReleaseRelation.SharedUniverse => title is null ? "Shared universe" : $"Shares a universe with {title}",
            _ => null
        };
    }
}
