using System.IO;
using System.Text.Json;
using System.Text.RegularExpressions;

namespace DshControl;

public record PluginCheckSummary(int Count, int Failed, int Updates, int SourceIssues);
internal record GitPluginReference(string Url, string Ref, string BaseSpec);
internal record PluginUpdatePlan(PluginItem Plugin, string IntentSpec, string InstallSpec, string Version, string Commit,
    string OriginalSpec, string OriginalVersion, string OriginalSource)
{
    public bool NeedsChange => IntentSpec != OriginalSpec || !string.IsNullOrEmpty(Plugin.SourceIssue)
        || (Commit.Length > 0 ? !PluginLock.SameCommit(Commit, Plugin.InstalledCommit) : Version != OriginalVersion);
}

public partial class UpdateService
{
    internal static bool IsExactVersion(string value) => Regex.IsMatch(value, @"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$");

    static (string Name, string Spec) NpmReference(string name, string spec)
    {
        if (!spec.StartsWith("npm:", StringComparison.OrdinalIgnoreCase)) return (name, spec);
        var match = Regex.Match(spec, @"^npm:(?<name>(?:@[^/@]+/)?[^/@]+)(?:@(?<spec>.+))?$");
        if (!match.Success) throw new InvalidDataException("npm 别名无效：" + name);
        return (match.Groups["name"].Value, match.Groups["spec"].Success ? match.Groups["spec"].Value : "latest");
    }

    /// <summary>一项 DSH 内核要求：来源（engines.dsh，或提出该要求的 @deepseek-ai/dsh* 包）与 semver 范围。</summary>
    internal sealed record KernelRequirement(string Source, string Range);

    /// <summary>查询指定包版本的 DSH 内核要求，规则同内核：顶层 engines.dsh 存在时单独生效，否则核对全部 @deepseek-ai/dsh* peer；
    /// 另把 dsh.engines.dsh（部分插件的写法，内核不读）作为作者声明一并核对。查询失败返回空表（不据此拦截）。</summary>
    async Task<List<KernelRequirement>> QueryKernelRequirementsAsync(string name, string version, string directory, CancellationToken cancellation)
    {
        try
        {
            var start = CommandRunner.PackageManager("npm", new[] { "view", name + "@" + version, "engines", "peerDependencies", "dsh", "--json" }, directory);
            var result = await CommandRunner.RunAsync(start, TimeSpan.FromSeconds(30), cancellation: cancellation);
            if (result.Cancelled) throw new OperationCanceledException(cancellation);
            if (!result.Ok || string.IsNullOrWhiteSpace(result.StandardOutput)) return new();
            using var document = JsonDocument.Parse(result.StandardOutput);
            return ParseKernelRequirements(document.RootElement);
        }
        catch (Exception error) when (error is not OperationCanceledException) { return new(); }
    }

    /// <summary>从 registry 元数据里提取内核要求。</summary>
    internal static List<KernelRequirement> ParseKernelRequirements(JsonElement root)
    {
        var requirements = new List<KernelRequirement>();
        if (root.ValueKind != JsonValueKind.Object) return requirements;
        static string Field(JsonElement holder, string key) => holder.ValueKind == JsonValueKind.Object
            && holder.TryGetProperty(key, out var value) && value.ValueKind == JsonValueKind.String ? value.GetString() : "";
        var engine = root.TryGetProperty("engines", out var engines) ? Field(engines, "dsh") : "";
        if (engine.Trim().Length > 0) requirements.Add(new("engines.dsh", engine));
        else if (root.TryGetProperty("peerDependencies", out var peers) && peers.ValueKind == JsonValueKind.Object)
            foreach (var peer in peers.EnumerateObject())
                if (peer.Name.StartsWith("@deepseek-ai/dsh", StringComparison.Ordinal) && peer.Value.ValueKind == JsonValueKind.String
                    && (peer.Value.GetString() ?? "").Trim().Length > 0)
                    requirements.Add(new(peer.Name, peer.Value.GetString()));
        var declared = root.TryGetProperty("dsh", out var metadata) && metadata.ValueKind == JsonValueKind.Object
            && metadata.TryGetProperty("engines", out var declaredEngines) ? Field(declaredEngines, "dsh") : "";
        if (declared.Trim().Length > 0 && !requirements.Any(requirement => requirement.Range == declared))
            requirements.Add(new("dsh.engines.dsh", declared));
        return requirements;
    }

    /// <summary>全部要求都满足为 true，任一不满足为 false；没有要求或全部无法解析时为 null（未知，不据此拦截）。</summary>
    internal static bool? EvaluateKernelRequirements(string kernel, IReadOnlyList<KernelRequirement> requirements)
    {
        if (requirements == null || requirements.Count == 0) return null;
        var unknown = false;
        foreach (var requirement in requirements)
        {
            var satisfied = SatisfiesRange(kernel, requirement.Range);
            if (satisfied == false) return false;
            if (satisfied == null) unknown = true;
        }
        return unknown ? null : true;
    }

    /// <summary>同 EvaluateKernelRequirements；该包该版本已在 compatibility.json 里为当前内核豁免（dsh plugin allow-version）时视为满足。</summary>
    internal static bool? EvaluateKernelRequirement(string kernel, IReadOnlyList<KernelRequirement> requirements, string profileDir, string name, string version)
    {
        var satisfied = EvaluateKernelRequirements(kernel, requirements);
        return satisfied == false && IsKernelExempt(profileDir, name, version, kernel) ? true : satisfied;
    }

    /// <summary>profile 的 compatibility.json 是否为该包的该版本豁免了这一版内核。</summary>
    internal static bool IsKernelExempt(string profileDir, string name, string version, string kernel)
    {
        try
        {
            var path = Path.Combine(profileDir, "compatibility.json");
            if (!File.Exists(path)) return false;
            using var document = JsonDocument.Parse(File.ReadAllText(path));
            if (document.RootElement.ValueKind != JsonValueKind.Object
                || !document.RootElement.TryGetProperty(name + "@" + version, out var runtimes) || runtimes.ValueKind != JsonValueKind.Array) return false;
            return runtimes.EnumerateArray().Any(runtime => runtime.ValueKind == JsonValueKind.String
                && string.Equals(runtime.GetString(), kernel, StringComparison.Ordinal));
        }
        catch (Exception error) when (error is IOException or JsonException) { return false; }
    }

    /// <summary>profile 里声明、但内核安装目录不提供的官方包（如 sidechat）中，对 @deepseek-ai/dsh* 依赖或 engines.dsh 的要求
    /// 已不满足给定内核的——它们必须与内核同版，内核升级后要跟着升。返回（包名, 已装版本）。</summary>
    internal static List<(string Name, string Installed)> KernelLockedOfficialPackages(string profileDir, string kernel)
    {
        var pending = new List<(string, string)>();
        try
        {
            using var manifest = JsonDocument.Parse(File.ReadAllText(Path.Combine(profileDir, "package.json")));
            if (manifest.RootElement.ValueKind != JsonValueKind.Object
                || !manifest.RootElement.TryGetProperty("dependencies", out var dependencies) || dependencies.ValueKind != JsonValueKind.Object) return pending;
            foreach (var dependency in dependencies.EnumerateObject())
            {
                if (!dependency.Name.StartsWith("@deepseek-ai/dsh-", StringComparison.Ordinal)) continue;
                var package = Path.Combine(profileDir, "node_modules", dependency.Name.Replace('/', Path.DirectorySeparatorChar), "package.json");
                if (!File.Exists(package)) continue;
                using var document = JsonDocument.Parse(File.ReadAllText(package));
                if (EvaluateKernelRequirements(kernel, ParseKernelRequirements(document.RootElement)) != false) continue;
                pending.Add((dependency.Name, document.RootElement.TryGetProperty("version", out var version) ? version.GetString() ?? "" : ""));
            }
        }
        catch (Exception error) when (error is IOException or JsonException) { }
        return pending;
    }

    /// <summary>把“必须与内核同版”的官方包升到与内核相同的版本并返回说明；无需处理时返回空串。install 由调用方提供：
    /// web 端走维护流程（可被恢复点回滚），桌面端在应用停止后直接执行。</summary>
    internal static async Task<string> FollowKernelLockedOfficialPackagesAsync(string profileDir, string kernel,
        Func<string[], Task<CommandResult>> install, CancellationToken cancellation)
    {
        if (string.IsNullOrWhiteSpace(kernel)) return "";
        var targets = new List<string>();
        var notes = new List<string>();
        foreach (var (name, installed) in KernelLockedOfficialPackages(profileDir, kernel))
        {
            var published = await CommandRunner.RunAsync(CommandRunner.PackageManager("npm",
                new[] { "view", name + "@" + kernel, "version", "--json" }, profileDir), TimeSpan.FromSeconds(30), cancellation: cancellation);
            if (!published.Ok) { notes.Add($"{name} {installed} 不满足内核 {kernel}，但 npm 上没有 {name}@{kernel}，暂时保留"); continue; }
            targets.Add(name + "@" + kernel);
        }
        if (targets.Count == 0) return string.Join("；", notes);
        var arguments = new[] { "add", "--save-exact" }.Concat(targets).ToArray();
        var result = await install(arguments);
        if (!result.Ok) throw new InvalidOperationException(CommandRunner.DescribeFailure(
            "官方包跟随内核升级 " + string.Join(", ", targets), "pnpm " + string.Join(" ", arguments), result));
        return "已跟随内核升级：" + string.Join("、", targets) + (notes.Count > 0 ? "；" + string.Join("；", notes) : "");
    }

    /// <summary>给人看的要求说明：对内核本体的要求只写范围，其余写“包名 范围”；多个依赖范围相同时合并成一项。</summary>
    internal static string DescribeKernelRequirements(IReadOnlyList<KernelRequirement> requirements)
    {
        if (requirements == null || requirements.Count == 0) return "";
        var ranges = requirements.Select(requirement => requirement.Range).Distinct().ToList();
        if (ranges.Count == 1 && requirements.Count > 1) return ranges[0] + "（" + requirements.Count + " 项依赖）";
        return string.Join("、", requirements.Select(requirement => requirement.Source is "engines.dsh" or "dsh.engines.dsh" or "@deepseek-ai/dsh"
            ? requirement.Range : requirement.Source + " " + requirement.Range));
    }

    async Task<string> QueryNpmVersionAsync(string name, string spec, string directory, CancellationToken cancellation)
    {
        var reference = NpmReference(name, spec);
        var start = CommandRunner.PackageManager("npm", new[] { "view", reference.Name + "@" + reference.Spec, "version", "--json" }, directory);
        var result = await CommandRunner.RunAsync(start, TimeSpan.FromSeconds(30), cancellation: cancellation);
        if (result.Cancelled) throw new OperationCanceledException(cancellation);
        if (!result.Ok) throw new InvalidOperationException(CommandRunner.DescribeFailure(
            $"npm 版本查询 {reference.Name}@{reference.Spec}", $"npm view {reference.Name}@{reference.Spec} version --json", result));
        using var document = JsonDocument.Parse(result.StandardOutput);
        var values = document.RootElement.ValueKind == JsonValueKind.Array
            ? document.RootElement.EnumerateArray().Select(value => value.GetString()).ToArray()
            : new[] { document.RootElement.GetString() };
        var version = "";
        foreach (var candidate in values.Where(value => value != null && IsExactVersion(value)))
            if (version.Length == 0 || IsNewer(candidate, version)) version = candidate;
        return version.Length > 0 ? version : throw new InvalidDataException(
            $"registry 未返回有效版本：{reference.Name}@{reference.Spec}。\n返回内容：{CommandRunner.Brief(result.StandardOutput)}");
    }

    internal static GitPluginReference ParseGitReference(string spec)
    {
        var pieces = spec.Split('#', 2);
        var source = pieces[0];
        string url;
        if (source.StartsWith("github:", StringComparison.OrdinalIgnoreCase))
        {
            var repository = source[7..];
            if (!Regex.IsMatch(repository, @"^[\w.-]+/[\w.-]+$")) throw new InvalidDataException("GitHub 仓库格式无效。");
            url = "https://github.com/" + repository.TrimEnd('/') + (repository.EndsWith(".git") ? "" : ".git");
        }
        else
        {
            url = source.StartsWith("git+", StringComparison.OrdinalIgnoreCase) ? source[4..] : source;
            if (!Uri.TryCreate(url, UriKind.Absolute, out var uri) || uri.Scheme is not ("https" or "ssh"))
                throw new InvalidDataException("暂不支持此 Git 来源，请使用 github:owner/repo 或 git+https / git+ssh。");
        }
        var reference = pieces.Length > 1 && pieces[1].Length > 0 ? pieces[1] : "HEAD";
        if (reference.StartsWith("semver:", StringComparison.OrdinalIgnoreCase))
            throw new InvalidDataException("Git semver ref 需要明确指定 tag 后更新。");
        return new(url, reference, source);
    }

    internal static Dictionary<string, string> ParseGitRefs(string output)
    {
        var result = new Dictionary<string, string>(StringComparer.Ordinal);
        foreach (var line in output.Split('\n', StringSplitOptions.RemoveEmptyEntries))
        {
            var parts = line.Trim().Split((char[])null, StringSplitOptions.RemoveEmptyEntries);
            if (parts.Length == 2 && Regex.IsMatch(parts[0], "^[0-9a-fA-F]{40}$")) result[parts[1]] = parts[0].ToLowerInvariant();
        }
        return result;
    }

    internal static string ResolveGitCommit(GitPluginReference source, Dictionary<string, string> references)
    {
        if (Regex.IsMatch(source.Ref, "^[0-9a-fA-F]{7,40}$")) return source.Ref.ToLowerInvariant();
        foreach (var name in source.Ref == "HEAD" ? new[] { "HEAD" }
            : new[] { "refs/heads/" + source.Ref, "refs/tags/" + source.Ref + "^{}", "refs/tags/" + source.Ref })
            if (references.TryGetValue(name, out var commit)) return commit;
        throw new InvalidDataException("远端不存在指定分支或 tag：" + source.Ref);
    }

    async Task<Dictionary<string, string>> QueryGitRefsAsync(GitPluginReference source, string directory, bool tags, CancellationToken cancellation)
    {
        var arguments = new List<string> { "ls-remote" };
        if (tags) arguments.Add("--tags");
        arguments.Add(source.Url);
        if (!tags) arguments.AddRange(source.Ref == "HEAD" ? new[] { "HEAD" }
            : new[] { "refs/heads/" + source.Ref, "refs/tags/" + source.Ref, "refs/tags/" + source.Ref + "^{}" });
        var start = CommandRunner.Create("git", arguments, directory);
        start.Environment["GIT_TERMINAL_PROMPT"] = "0";
        var result = await CommandRunner.RunAsync(start, TimeSpan.FromSeconds(30), cancellation: cancellation);
        if (result.Cancelled) throw new OperationCanceledException(cancellation);
        if (!result.Ok) throw new InvalidOperationException(CommandRunner.DescribeFailure(
            $"Git 引用查询 {source.Url}#{source.Ref}", $"git ls-remote {source.Url} #{source.Ref}", result));
        return ParseGitRefs(result.StandardOutput);
    }

    static string RepositoryUrl(JsonElement value)
    {
        if (value.ValueKind == JsonValueKind.String) return value.GetString() ?? "";
        if (value.ValueKind == JsonValueKind.Object && value.TryGetProperty("url", out var url)) return url.GetString() ?? "";
        return "";
    }

    static string NormalizeRepository(string value)
    {
        var url = (value ?? "").Trim().ToLowerInvariant();
        if (url.StartsWith("git+")) url = url[4..];
        if (url.StartsWith("github:")) url = "https://github.com/" + url[7..];
        url = url.TrimEnd('/').EndsWith(".git") ? url[..^4] : url.TrimEnd('/');
        return url;
    }

    async Task<(bool ok, string detail)> VerifyRemoteIdentityAsync(PluginItem plugin, CancellationToken cancellation)
    {
        var manifestPath = Path.Combine(plugin.PackageDirectory, "package.json");
        if (!File.Exists(manifestPath)) return (false, "本地 package.json 不存在：" + manifestPath);
        string localRepository;
        try
        {
            using var manifest = JsonDocument.Parse(File.ReadAllText(manifestPath));
            localRepository = manifest.RootElement.TryGetProperty("repository", out var repository) ? RepositoryUrl(repository) : "";
        }
        catch (Exception error) when (error is IOException or JsonException)
        {
            return (false, "本地 package.json 无法读取：" + error.Message);
        }
        if (string.IsNullOrWhiteSpace(localRepository)) return (false, "本地包未声明 repository。");
        var reference = NpmReference(plugin.Name, plugin.Spec);
        var start = CommandRunner.PackageManager("npm", new[] { "view", reference.Name, "repository", "--json" }, plugin.ProfileDir);
        var result = await CommandRunner.RunAsync(start, TimeSpan.FromSeconds(30), cancellation: cancellation);
        if (result.Cancelled) throw new OperationCanceledException(cancellation);
        if (!result.Ok) return (false, CommandRunner.DescribeFailure(
            $"npm 同名包身份查询 {reference.Name}", $"npm view {reference.Name} repository --json", result));
        string remoteRepository;
        try
        {
            using var document = JsonDocument.Parse(result.StandardOutput);
            remoteRepository = document.RootElement.ValueKind == JsonValueKind.Object
                ? RepositoryUrl(document.RootElement) : RepositoryUrl(document.RootElement);
        }
        catch (JsonException error) { return (false, "npm 身份返回无效 JSON：" + error.Message + "\n" + CommandRunner.Brief(result.StandardOutput)); }
        var matches = NormalizeRepository(localRepository).Equals(NormalizeRepository(remoteRepository), StringComparison.OrdinalIgnoreCase);
        return (matches, "本地 repository：" + localRepository + "\nnpm repository：" + (remoteRepository.Length > 0 ? remoteRepository : "未声明"));
    }


    public async Task<PluginCheckSummary> CheckPluginsAsync(IReadOnlyList<PluginItem> plugins,
        CancellationToken cancellation = default, Action<string> progress = null)
    {
        var completed = 0;
        var (kernel, _) = LocalDshVersion();
        await Parallel.ForEachAsync(plugins, new ParallelOptions { MaxDegreeOfParallelism = 4, CancellationToken = cancellation }, async (plugin, token) =>
        {
            plugin.CheckError = "";
            plugin.TargetVersion = plugin.TargetCommit = "";
            plugin.Latest = "未检查";
            plugin.KernelVersion = kernel;
            plugin.TargetKernelRange = plugin.LatestKernelRange = "";
            plugin.TargetKernelSatisfied = plugin.LatestKernelSatisfied = null;
            try
            {
                if (plugin.IsCore) plugin.Detail = plugin.Policy;
                else if (plugin.IsGit)
                {
                    var source = ParseGitReference(plugin.Spec);
                    if (SpecUpdatable(plugin.Spec))
                    {
                        plugin.TargetCommit = ResolveGitCommit(source, await QueryGitRefsAsync(source, plugin.ProfileDir, false, token));
                        plugin.Latest = source.Ref + "@" + plugin.TargetCommit[..8];
                        plugin.Detail = PluginLock.SameCommit(plugin.TargetCommit, plugin.InstalledCommit) ? "当前提交已同步" : "目标提交待更新";
                    }
                    else
                    {
                        var tags = await QueryGitRefsAsync(source, plugin.ProfileDir, true, token);
                        plugin.Latest = tags.Keys.Where(name => name.StartsWith("refs/tags/") && !name.EndsWith("^{}"))
                            .Select(name => name[10..]).Where(name => IsExactVersion(name.TrimStart('v', 'V')))
                            .Aggregate(plugin.Installed, (latest, tag) => IsNewer(tag, latest) ? tag : latest);
                        plugin.Detail = IsNewer(plugin.Latest, plugin.Installed) ? "有新版（固定 ref）" : "固定 ref；未发现新版本";
                    }
                }
                else
                {
                    var reference = NpmReference(plugin.Name, plugin.Spec);
                    try { plugin.Latest = await QueryNpmVersionAsync(reference.Name, "latest", plugin.ProfileDir, token); }
                    catch (Exception error) when (plugin.IsLocal && error is not OperationCanceledException)
                    {
                        plugin.Latest = "npm 未发布";
                        plugin.Detail = $"本地链接；npm registry 无远端发布，继续由源码维护。\n{CommandRunner.Brief(error.Message)}";
                        return;
                    }
                    if (plugin.IsLocal)
                    {
                        var identity = await VerifyRemoteIdentityAsync(plugin, token);
                        plugin.RemoteIdentityVerified = identity.ok;
                        plugin.Detail = identity.ok
                            ? IsNewer(plugin.Latest, plugin.Installed) ? "本地链接；远端身份一致，可切换发布版" : "本地链接；远端无更新"
                            : "本地链接；npm 同名包身份不一致，保留本地版本。\n" + identity.detail;
                        return;
                    }
                    plugin.TargetVersion = reference.Spec == "latest" ? plugin.Latest
                        : await QueryNpmVersionAsync(plugin.Name, plugin.Spec, plugin.ProfileDir, token);
                    if (!plugin.IsCore && !plugin.IsIndirect && IsExactVersion(plugin.TargetVersion) && plugin.TargetVersion != plugin.Installed)
                    {
                        var requirements = await QueryKernelRequirementsAsync(reference.Name, plugin.TargetVersion, plugin.ProfileDir, token);
                        plugin.TargetKernelRange = DescribeKernelRequirements(requirements);
                        plugin.TargetKernelSatisfied = EvaluateKernelRequirement(kernel, requirements, plugin.ProfileDir, reference.Name, plugin.TargetVersion);
                    }
                    if (!plugin.IsCore && !plugin.IsIndirect && IsExactVersion(plugin.Latest) && plugin.Latest != plugin.Installed
                        && plugin.Latest != plugin.TargetVersion)
                    {
                        var requirements = await QueryKernelRequirementsAsync(reference.Name, plugin.Latest, plugin.ProfileDir, token);
                        plugin.LatestKernelRange = DescribeKernelRequirements(requirements);
                        plugin.LatestKernelSatisfied = EvaluateKernelRequirement(kernel, requirements, plugin.ProfileDir, reference.Name, plugin.Latest);
                    }
                    plugin.Detail = IsNewer(plugin.TargetVersion, plugin.Installed)
                        ? plugin.IsIndirect ? "有新版；由入口维护"
                            : plugin.TargetKernelSatisfied == false ? "声明内可更新；需内核 " + plugin.TargetKernelRange : "声明内可更新"
                        : IsNewer(plugin.Latest, plugin.Installed)
                            ? plugin.IsPinned ? "有新版（固定 " + plugin.Spec + "）" : "有新版（" + plugin.Spec + " 范围外）"
                        : plugin.Latest == plugin.Installed ? "当前已是最新" : "当前版本高于 latest";
                }
            }
            catch (Exception error) when (error is not OperationCanceledException)
            {
                plugin.Latest = "检查失败";
                plugin.TargetVersion = plugin.TargetCommit = "";
                plugin.CheckError = CommandRunner.Redact(error.Message);
                plugin.Detail = "检查失败，可重试";
            }
            finally
            {
                plugin.CheckedAt = DateTime.UtcNow;
                progress?.Invoke($"检查 {Interlocked.Increment(ref completed)}/{plugins.Count} · {plugin.Name}");
            }
        });
        return new(plugins.Count, plugins.Count(plugin => plugin.CheckError.Length > 0),
            plugins.Count(plugin => plugin.HasUpdate && (plugin.CanUpdate || plugin.CanAdvance || plugin.IsIndirect)), plugins.Count(plugin => plugin.SourceIssue.Length > 0));
    }

    async Task<PluginUpdatePlan> ResolvePlanAsync(PluginItem plugin, string intent, CancellationToken cancellation)
    {
        if (!Regex.IsMatch(plugin.Name, @"^(?:@[a-zA-Z0-9._-]+/)?[a-zA-Z0-9_][a-zA-Z0-9._-]*$"))
            throw new InvalidDataException("插件名称格式无效。");
        var current = Profiles().Single(profile => profile.Dir == plugin.ProfileDir).Plugins.Single(item => !item.IsIndirect && item.Name == plugin.Name);
        var lockError = PluginLock.Read(current.ProfileDir).Error;
        if (lockError.Length > 0) throw new InvalidDataException(lockError + "；请先修复格式，未停止服务。");
        if (current.Spec != plugin.Spec || current.Installed != plugin.Installed || current.ResolvedSource != plugin.ResolvedSource)
            throw new InvalidOperationException("插件列表已过期，请刷新后重试：" + plugin.Name);
        var requested = new PluginItem { Name = plugin.Name, Spec = intent };
        if (requested.IsGit)
        {
            var source = ParseGitReference(intent);
            var commit = Regex.IsMatch(source.Ref, "^[0-9a-fA-F]{7,40}$") ? source.Ref
                : ResolveGitCommit(source, await QueryGitRefsAsync(source, plugin.ProfileDir, false, cancellation));
            return new(current, intent, source.BaseSpec + "#" + commit, "", commit,
                current.Spec, current.Installed, current.ResolvedSource);
        }
        var version = await QueryNpmVersionAsync(plugin.Name, intent, plugin.ProfileDir, cancellation);
        var npm = NpmReference(plugin.Name, intent);
        var requirements = await QueryKernelRequirementsAsync(npm.Name, version, plugin.ProfileDir, cancellation);
        var (kernel, _) = LocalDshVersion();
        if (EvaluateKernelRequirement(kernel, requirements, plugin.ProfileDir, npm.Name, version) == false)
            throw new InvalidDataException(
                $"{plugin.Name} {version} 要求 DSH 内核 {DescribeKernelRequirements(requirements)}，当前内核 {kernel}；DSH 启动时会跳过它，所以未安装。"
                + $"请先在「版本与备份」升级 DSH 内核，再更新此插件；确要安装可先执行 dsh plugin allow-version {npm.Name}@{version} --dsh-version {kernel} --accept-risk。");
        var install = intent.StartsWith("npm:", StringComparison.OrdinalIgnoreCase) ? "npm:" + npm.Name + "@" + version : version;
        return new(current, intent, install, version, "", current.Spec, current.Installed, current.ResolvedSource);
    }

    void EnsurePlanCurrent(PluginUpdatePlan plan)
    {
        var current = Profiles().Single(profile => profile.Dir == plan.Plugin.ProfileDir).Plugins.Single(plugin => !plugin.IsIndirect && plugin.Name == plan.Plugin.Name);
        if (current.Spec != plan.OriginalSpec || current.Installed != plan.OriginalVersion || current.ResolvedSource != plan.OriginalSource)
            throw new InvalidOperationException("目标解析后依赖被其他程序修改，请刷新再重试：" + plan.Plugin.Name);
    }

    static void VerifyInstalledPlan(PluginUpdatePlan plan)
    {
        var version = InstalledVersion(plan.Plugin.ProfileDir, plan.Plugin.Name);
        if (string.IsNullOrEmpty(version)) throw new InvalidOperationException(plan.Plugin.Name + " 更新后缺少安装产物。");
        if (plan.Version.Length > 0 && version != plan.Version)
            throw new InvalidOperationException($"{plan.Plugin.Name} 目标 {plan.Version}，实际 {version}；命令完成但目标未安装。");
        var installed = new PluginItem { Name = plan.Plugin.Name, Spec = plan.InstallSpec };
        var snapshot = PluginLock.Read(plan.Plugin.ProfileDir);
        snapshot.Inspect(installed);
        if (snapshot.Error.Length > 0 || installed.ResolvedSource.Length == 0)
            throw new InvalidOperationException(plan.Plugin.Name + " 安装后的锁文件来源无法核对。");
        if (plan.Commit.Length > 0 && !PluginLock.SameCommit(plan.Commit, installed.InstalledCommit))
            throw new InvalidOperationException(plan.Plugin.Name + " 目标提交未安装，实际来源：" + installed.ResolvedSource);
        if (installed.ResolvedSource.StartsWith("file:", StringComparison.OrdinalIgnoreCase)
            || installed.ResolvedSource.StartsWith("link:", StringComparison.OrdinalIgnoreCase))
            throw new InvalidOperationException(plan.Plugin.Name + " 仍解析到本地归档，不能报告远端更新成功。");
    }
}
