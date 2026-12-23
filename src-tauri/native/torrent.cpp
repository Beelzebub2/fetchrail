#ifdef _WIN32
#define NOMINMAX
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <winsock2.h>
#include <windows.h>
#endif
#include <libtorrent/session.hpp>
#include <libtorrent/session_params.hpp>
#include <libtorrent/mmap_disk_io.hpp>
#include <libtorrent/ip_filter.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/torrent_info.hpp>
#include <libtorrent/torrent_status.hpp>
#include <libtorrent/peer_info.hpp>
#include <libtorrent/alert_types.hpp>
#include <libtorrent/magnet_uri.hpp>
#include <libtorrent/read_resume_data.hpp>
#include <libtorrent/write_resume_data.hpp>
#include <libtorrent/load_torrent.hpp>
#include <libtorrent/create_torrent.hpp>
#include <libtorrent/hex.hpp>
#include <libtorrent/version.hpp>
#include "json.hpp"
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <filesystem>
#include <map>
#include <set>
#include <algorithm>
#include <cctype>
#include <optional>
#include <chrono>
#include <deque>
#include <thread>
#include <random>
#include <atomic>
#ifndef _WIN32
#include <fcntl.h>
#include <unistd.h>
#endif

namespace lt = libtorrent;
namespace fs = std::filesystem;
using json = nlohmann::json;

static std::string path_key(fs::path path, bool canonical = true) {
    path = (canonical ? fs::weakly_canonical(path) : path).lexically_normal();
#ifdef _WIN32
    auto wide = path.wstring();
    std::wstring lower(wide.size(), L'\0');
    if (!LCMapStringEx(LOCALE_NAME_INVARIANT, LCMAP_LOWERCASE, wide.data(), int(wide.size()), lower.data(), int(lower.size()), nullptr, nullptr, 0))
        throw std::runtime_error("Could not normalize the destination path");
    return fs::path(lower).u8string();
#else
    return path.u8string();
#endif
}

static std::vector<char> read_file(std::string const& path) {
    std::ifstream f(fs::u8path(path), std::ios::binary);
    if (!f) throw std::runtime_error("Cannot read torrent metadata or resume file");
    f.seekg(0, std::ios::end);
    auto size = f.tellg();
    if (size < 0 || size > 32 * 1024 * 1024) throw std::runtime_error("Torrent metadata exceeds 32 MiB");
    f.seekg(0);
    std::vector<char> bytes(static_cast<size_t>(size));
    if (!f.read(bytes.data(), size)) throw std::runtime_error("Incomplete torrent metadata");
    return bytes;
}

static bool checkpoint_exists(std::string const& path) {
    std::error_code error;
    auto status = fs::symlink_status(fs::u8path(path), error);
    return !error && fs::is_regular_file(status);
}

static void write_file(std::string const& path, std::vector<char> const& bytes) {
    auto dest = fs::u8path(path), temp = fs::u8path(path + "." + std::to_string(std::random_device{}()) + ".tmp");
    fs::create_directories(dest.parent_path());
#ifdef _WIN32
    auto file = CreateFileW(temp.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (file == INVALID_HANDLE_VALUE) throw std::runtime_error("Cannot open torrent checkpoint for durable flush");
    DWORD written = 0;
    auto flushed = WriteFile(file, bytes.data(), DWORD(bytes.size()), &written, nullptr) && written == bytes.size() && FlushFileBuffers(file);
    CloseHandle(file);
    if (!flushed) { fs::remove(temp); throw std::runtime_error("Cannot flush torrent checkpoint"); }
    if (!MoveFileExW(temp.c_str(), dest.c_str(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)) {
        fs::remove(temp);
        throw std::runtime_error("Cannot replace torrent state");
    }
#else
    auto file = ::open(temp.c_str(), O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0600);
    if (file < 0) throw std::runtime_error("Cannot open torrent checkpoint for durable flush");
    size_t offset = 0;
    while (offset < bytes.size()) {
        auto count = ::write(file, bytes.data() + offset, bytes.size() - offset);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) { ::close(file); fs::remove(temp); throw std::runtime_error("Cannot write torrent checkpoint"); }
        offset += size_t(count);
    }
    auto flushed = ::fsync(file); ::close(file);
    if (flushed != 0) { fs::remove(temp); throw std::runtime_error("Cannot flush torrent checkpoint"); }
    try { fs::rename(temp, dest); } catch (...) { fs::remove(temp); throw; }
    auto directory = ::open(dest.parent_path().c_str(), O_RDONLY | O_DIRECTORY);
    if (directory < 0) throw std::runtime_error("Cannot flush torrent state directory");
    flushed = ::fsync(directory); ::close(directory);
    if (flushed != 0) throw std::runtime_error("Cannot flush torrent state directory");
#endif
}

static json hashes(lt::info_hash_t const& h) {
    json out = json::array();
    if (h.has_v1()) out.push_back(lt::aux::to_hex(h.v1));
    if (h.has_v2()) out.push_back(lt::aux::to_hex(h.v2));
    return out;
}

static json metadata(lt::torrent_info const& ti) {
    json files = json::array();
    std::set<std::string> seen;
    for (auto i : ti.layout().file_range()) {
        if (ti.layout().pad_file_at(i)) continue;
        if (ti.layout().file_flags(i) & lt::file_storage::flag_symlink)
            throw std::runtime_error("Torrents containing symlinks are not supported");
        auto path = ti.layout().file_path(i);
        auto parsed = fs::u8path(path);
        if (parsed.is_absolute() || parsed.has_root_name()) throw std::runtime_error("Unsafe torrent file path");
        for (auto const& part : parsed) {
            auto name = part.u8string();
            if (name == ".." || name == "." || name.find(':') != std::string::npos)
                throw std::runtime_error("Unsafe torrent file path");
        }
        auto key = path_key(parsed, false);
        if (!seen.insert(key).second) throw std::runtime_error("Colliding torrent file names");
        files.push_back({{"index", int(i)}, {"path", path}, {"size", ti.layout().file_size(i)}, {"priority", 4}, {"downloaded", 0}});
    }
    if (files.empty()) throw std::runtime_error("Torrent has no payload files");
    return {{"name", ti.name()}, {"hashes", hashes(ti.info_hashes())}, {"private", ti.priv()},
        {"totalBytes", ti.total_size()}, {"files", files}, {"fileCount", ti.num_files()}, {"pieceLength", ti.piece_length()}, {"pieces", ti.num_pieces()}};
}

using CreationProgress = bool (*)(void*, std::uint64_t, std::uint64_t);
static json create_metadata(json const& c, CreationProgress progress = nullptr, void* context = nullptr) {
    auto report = [&](std::uint64_t done, std::uint64_t total) {
        if (progress && !progress(context, done, total))
            throw std::runtime_error("Torrent creation cancelled before metadata publication");
    };
    report(0, 0);
    auto files = lt::list_files(c.at("path").get<std::string>(), [&](std::string const&) { report(0, 0); return true; });
    auto flags = lt::create_flags_t{};
    if (c.value("format", "hybrid") == "v1") flags |= lt::create_torrent::v1_only;
    if (c.value("format", "hybrid") == "v2") flags |= lt::create_torrent::v2_only;
    lt::create_torrent creator(files, c.value("pieceLength", 0), flags);
    for (auto const& tracker : c.value("trackers", json::array())) creator.add_tracker(tracker.get<std::string>());
    creator.set_priv(c.value("private", false));
    auto total = std::uint64_t(std::max(0, creator.num_pieces()));
    std::atomic<std::uint64_t> completed{0};
    report(0, total);
    lt::set_piece_hashes(creator, fs::u8path(c.at("path").get<std::string>()).parent_path().u8string(),
        [&](lt::piece_index_t) { report(std::min(total, ++completed), total); });
    report(total, total);
    auto bytes = creator.generate_buf();
    report(total, total);
    // Preserve the existing durable atomic output replacement. Cancellation is
    // checked before publication; an already in-flight filesystem call is not undone.
    write_file(c.at("output"), bytes);
    return {{"path", c.at("output")}};
}

static lt::settings_pack network_settings(json const& c) {
    lt::settings_pack p;
    p.set_bool(lt::settings_pack::enable_dht, c.value("dht", true));
    p.set_bool(lt::settings_pack::enable_lsd, c.value("lsd", true));
    p.set_bool(lt::settings_pack::enable_upnp, c.value("upnp", true));
    p.set_bool(lt::settings_pack::enable_natpmp, c.value("upnp", true));
    p.set_int(lt::settings_pack::connections_limit, c.value("connections", 500));
    p.set_str(lt::settings_pack::outgoing_interfaces, c.value("outgoingInterfaces", ""));
    p.set_str(lt::settings_pack::listen_interfaces, c.value("listenInterfaces", "0.0.0.0:0,[::]:0"));
    p.set_int(lt::settings_pack::out_enc_policy, c.value("encryption", 1));
    p.set_int(lt::settings_pack::in_enc_policy, c.value("encryption", 1));
    auto protocol = c.value("protocol", 0);
    p.set_bool(lt::settings_pack::enable_incoming_tcp, protocol != 2);
    p.set_bool(lt::settings_pack::enable_outgoing_tcp, protocol != 2);
    p.set_bool(lt::settings_pack::enable_incoming_utp, protocol != 1);
    p.set_bool(lt::settings_pack::enable_outgoing_utp, protocol != 1);
    p.set_int(lt::settings_pack::proxy_type, c.value("proxyType", 0));
    p.set_str(lt::settings_pack::proxy_hostname, c.value("proxyHost", ""));
    p.set_int(lt::settings_pack::proxy_port, c.value("proxyPort", 0));
    p.set_str(lt::settings_pack::proxy_username, c.value("proxyUsername", ""));
    p.set_str(lt::settings_pack::proxy_password, c.value("proxyPassword", ""));
    p.set_bool(lt::settings_pack::proxy_peer_connections, true);
    p.set_bool(lt::settings_pack::proxy_tracker_connections, true);
    p.set_bool(lt::settings_pack::proxy_hostnames, true);
    return p;
}

struct Job {
    lt::torrent_handle handle;
    bool importing = false;
    std::string resume_path;
    std::string metadata_path;
    std::string error;
    bool moving = false;
    std::optional<lt::torrent_status> cached;
    std::chrono::steady_clock::time_point cached_at = std::chrono::steady_clock::now();
    bool flushed = false;
    bool flushing = false;
    int pending_saves = 0;
    bool saved_checkpoint = false;
    std::string checkpoint_error;
    bool removing = false;
    bool removed = false;
    int hash_failures = 0, file_errors = 0, engine_errors = 0, metadata_failures = 0, checkpoint_errors = 0;
    std::set<std::string> paths;
    std::set<std::string> moving_paths;
    std::deque<json> activity;
    std::optional<std::chrono::steady_clock::time_point> checkpoint_at;
    std::optional<std::chrono::steady_clock::time_point> payload_progress_at;
    std::int64_t last_payload = 0;
    void observe(lt::torrent_status const& status) {
        auto now = std::chrono::steady_clock::now();
        bool receiving = !(status.flags & lt::torrent_flags::paused) && status.has_metadata && !status.is_finished && !status.errc && !status.moving_storage
            && status.state != lt::torrent_status::checking_files && status.state != lt::torrent_status::checking_resume_data;
        if (!receiving) payload_progress_at.reset();
        else if (!payload_progress_at || status.total_payload_download != last_payload) payload_progress_at = now;
        last_payload = status.total_payload_download;
        cached = status; cached_at = now;
    }
};

struct Engine {
    std::unique_ptr<lt::session> session;
    std::map<std::string, Job> jobs;
    std::map<lt::torrent_handle, std::string> owners;
    std::vector<json> events;
    std::string root;
    std::string listen_request;
    int listen_retries = 0;
    std::map<std::string, std::string> path_owners;
    std::deque<json> session_activity;
    void (*yield_control)(void*) = nullptr;
    void* yield_context = nullptr;
    std::uint64_t alert_drops = 0; // Overflow notifications, not an unknowable count of lost alerts.
    int session_download_limit = 0, session_upload_limit = 0, session_connection_limit = 500;
    bool available(std::string const& key, std::string const& id = "") const {
        auto owned = [&](std::string const& path) { auto it = path_owners.find(path); return it != path_owners.end() && it->second != id; };
        if (owned(key)) return false;
        auto path = fs::u8path(key);
        for (auto parent = path.parent_path(); parent != path; path = parent, parent = parent.parent_path())
            if (owned(parent.u8string())) return false;
        auto prefix = key + char(fs::path::preferred_separator);
        for (auto it = path_owners.lower_bound(prefix); it != path_owners.end() && it->first.compare(0, prefix.size(), prefix) == 0; ++it)
            if (it->second != id) return false;
        return true;
    }
    std::set<std::string> claim(std::string const& id, std::string const& directory, json const& info) {
        std::set<std::string> paths;
        for (auto const& file : info["files"]) {
            auto key = path_key(fs::u8path(directory) / fs::u8path(file["path"].get<std::string>()));
            if (!available(key, id)) throw std::runtime_error("Another transfer owns this payload path. Choose another folder.");
            paths.insert(std::move(key));
        }
        for (auto const& path : paths) path_owners[path] = id;
        return paths;
    }
    void release(std::set<std::string> const& paths) { for (auto const& path : paths) path_owners.erase(path); }
    lt::session& get_session(json const& config = json::object()) {
        if (!session) {
            listen_request = config.value("listenInterfaces", "0.0.0.0:0,[::]:0");
            auto p = network_settings(config);
            session_connection_limit = std::max(0, config.value("connections", 500));
            session_download_limit = std::max(0, config.value("downloadLimit", 0));
            session_upload_limit = std::max(0, config.value("uploadLimit", 0));
            p.set_int(lt::settings_pack::download_rate_limit, session_download_limit);
            p.set_int(lt::settings_pack::upload_rate_limit, session_upload_limit);
            p.set_str(lt::settings_pack::user_agent, "Fetchrail/" FETCHRAIL_APP_VERSION " libtorrent/" LIBTORRENT_VERSION);
            p.set_int(lt::settings_pack::alert_mask, lt::alert_category::error | lt::alert_category::storage | lt::alert_category::status | lt::alert_category::connect | lt::alert_category::tracker);
            p.set_int(lt::settings_pack::alert_queue_size, 4096);
            p.set_int(lt::settings_pack::hashing_threads, std::clamp(int(std::thread::hardware_concurrency() / 2), 2, 8));
            p.set_int(lt::settings_pack::aio_threads, std::clamp(int(std::thread::hardware_concurrency()), 4, 16));
            p.set_int(lt::settings_pack::max_out_request_queue, 2000);
            p.set_int(lt::settings_pack::max_allowed_in_request_queue, 2000);
            p.set_int(lt::settings_pack::send_buffer_watermark, 8 * 1024 * 1024);
            p.set_int(lt::settings_pack::send_buffer_low_watermark, 1 * 1024 * 1024);
            p.set_int(lt::settings_pack::send_buffer_watermark_factor, 150);
            p.set_int(lt::settings_pack::max_queued_disk_bytes, 16 * 1024 * 1024);
            p.set_int(lt::settings_pack::file_pool_size, 200);
            p.set_int(lt::settings_pack::connection_speed, 100);
            p.set_int(lt::settings_pack::mixed_mode_algorithm, lt::settings_pack::prefer_tcp);
            // Windows defaults to write-through, which serializes every validated piece.
            // Let the OS coalesce writes, then flush explicitly before completion/resume.
            p.set_int(lt::settings_pack::disk_io_write_mode, lt::settings_pack::enable_os_cache);
            p.set_int(lt::settings_pack::disk_io_read_mode, lt::settings_pack::enable_os_cache);
            lt::session_params params(p);
#if defined(_WIN64)
            // The 2.1 default is the experimental pread backend. Use the mature
            // Windows mapping backend; never mix mapped reads with normal writes.
            params.disk_io_constructor = lt::mmap_disk_io_constructor;
#endif
            session = std::make_unique<lt::session>(std::move(params));
            // Include private and loopback peers in the shared app bandwidth cap.
            lt::ip_filter classes;
            auto global = 1u << static_cast<std::uint32_t>(lt::session::global_peer_class_id);
            classes.add_rule(lt::address_v4::any(), lt::address_v4::broadcast(), global);
            classes.add_rule(lt::address_v6::any(), lt::make_address("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"), global);
            session->set_peer_class_filter(classes);
        }
        return *session;
    }
    Job& job(std::string const& id) {
        auto i = jobs.find(id);
        if (i == jobs.end()) throw std::runtime_error("Torrent is not loaded");
        return i->second;
    }
    void save(Job& j, bool modified_only = false) {
        if (j.pending_saves) return;
        j.checkpoint_error.clear(); // A new explicit save is a new retry generation.
        ++j.pending_saves;
        auto flags = lt::torrent_handle::save_info_dict | lt::torrent_handle::flush_disk_cache;
        if (modified_only && j.saved_checkpoint && checkpoint_exists(j.resume_path)) flags |= lt::torrent_handle::only_if_modified;
        try { j.handle.save_resume_data(flags); }
        catch (std::exception const& e) { --j.pending_saves; j.checkpoint_error = e.what(); throw; }
    }
    template<class Predicate> void wait(Predicate done) {
        auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(15);
        while (!done()) {
            if (std::chrono::steady_clock::now() >= deadline) throw std::runtime_error("Timed out waiting for torrent storage. Retry the operation.");
            session->wait_for_alert(std::chrono::milliseconds(100));
            drain();
            // Only the owning Rust control thread can reenter here. It services
            // bounded read/control requests; conflicting storage mutations stay queued.
            if (yield_control) yield_control(yield_context);
        }
    }
    void drain() {
        if (!session) return;
        std::vector<lt::alert*> alerts;
        session->pop_alerts(&alerts);
        bool retry_listen = false;
        for (auto a : alerts) {
            if (lt::alert_cast<lt::alerts_dropped_alert>(a)) ++alert_drops;
#ifdef _WIN32
            // Windows reserves different TCP and UDP ranges. An automatic TCP
            // port can be forbidden to UDP; retry without changing interfaces.
            if (auto failed = lt::alert_cast<lt::listen_failed_alert>(a)) {
                bool automatic = listen_request.find(":0,") != std::string::npos
                    || (listen_request.size() >= 2 && listen_request.compare(listen_request.size() - 2, 2, ":0") == 0);
                if (automatic && failed->op == lt::operation_t::sock_bind
                    && (failed->error.value() == WSAEACCES || failed->error.value() == WSAEADDRINUSE)) retry_listen = true;
            }
#endif
            if (auto updated = lt::alert_cast<lt::state_update_alert>(a)) {
                for (auto const& s : updated->status) {
                    auto owner = owners.find(s.handle);
                    if (owner != owners.end()) jobs.at(owner->second).observe(s);
                }
                continue;
            }
            auto ta = dynamic_cast<lt::torrent_alert*>(a);
            auto owner = ta ? owners.find(ta->handle) : owners.end();
            auto it = owner != owners.end() ? jobs.find(owner->second) : jobs.end();
            if (it == jobs.end()) {
                session_activity.push_back({{"time", std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::system_clock::now().time_since_epoch()).count()}, {"message", a->message()}});
                if (session_activity.size() > 100) session_activity.pop_front();
                continue;
            }
            auto& j = it->second;
            if (j.removing) {
                // Alerts queued before removal can outlive the native handle.
                if (lt::alert_cast<lt::torrent_removed_alert>(a)) j.removed = true;
                continue;
            }
            if (!lt::alert_cast<lt::save_resume_data_alert>(a)) {
                j.activity.push_back({{"time", std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::system_clock::now().time_since_epoch()).count()}, {"message", a->message()}});
                if (j.activity.size() > 100) j.activity.pop_front();
            }
            try {
                if (lt::alert_cast<lt::torrent_finished_alert>(a)) {
                    j.flushed = false; j.flushing = true; j.handle.flush_cache();
                } else if (lt::alert_cast<lt::cache_flushed_alert>(a)) {
                    j.flushed = true; j.flushing = false;
                } else if (lt::alert_cast<lt::hash_failed_alert>(a)) {
                    j.hash_failures = std::min(j.hash_failures + 1, 1000000);
                } else if (lt::alert_cast<lt::file_error_alert>(a)) {
                    j.file_errors = std::min(j.file_errors + 1, 1000000);
                } else if (lt::alert_cast<lt::metadata_failed_alert>(a)) {
                    j.metadata_failures = std::min(j.metadata_failures + 1, 1000000);
                } else if (auto s = lt::alert_cast<lt::save_resume_data_alert>(a)) {
                    j.pending_saves = std::max(0, j.pending_saves - 1);
                    j.checkpoint_error = "Cannot write torrent checkpoint";
                    try { write_file(j.resume_path, lt::write_resume_data_buf(s->params)); }
                    catch (std::exception const& e) {
                        j.checkpoint_errors = std::min(j.checkpoint_errors + 1, 1000000);
                        j.checkpoint_error = e.what();
                        events.push_back({{"id", it->first}, {"type", "checkpointError"}, {"message", j.checkpoint_error}});
                        continue;
                    }
                    j.saved_checkpoint = true; j.checkpoint_error.clear();
                    j.checkpoint_at = std::chrono::steady_clock::now();
                } else if (auto s = lt::alert_cast<lt::save_resume_data_failed_alert>(a)) {
                    j.pending_saves = std::max(0, j.pending_saves - 1);
                    if (s->error != lt::errors::resume_data_not_modified || !j.saved_checkpoint || !checkpoint_exists(j.resume_path)) {
                        j.checkpoint_errors = std::min(j.checkpoint_errors + 1, 1000000);
                        j.checkpoint_error = s->error.message();
                        events.push_back({{"id", it->first}, {"type", "checkpointError"}, {"message", j.checkpoint_error}});
                    }
                } else if (lt::alert_cast<lt::torrent_removed_alert>(a)) {
                    j.removed = true;
                } else if (lt::alert_cast<lt::metadata_received_alert>(a)) {
                    auto ti = j.handle.torrent_file();
                    auto m = metadata(*ti);
                    lt::add_torrent_params p; p.ti = std::const_pointer_cast<lt::torrent_info>(ti);
                    for (auto const& tracker : j.handle.trackers()) { p.trackers.push_back(tracker.url); p.tracker_tiers.push_back(tracker.tier); }
                    for (auto const& seed : j.handle.url_seeds()) p.url_seeds.push_back(seed);
                    write_file(j.metadata_path, lt::write_torrent_file_buf(p, lt::write_flags::allow_missing_piece_layer));
                    events.push_back({{"id", it->first}, {"type", "metadata"}, {"metadata", m}});
                } else if (auto e = lt::alert_cast<lt::torrent_error_alert>(a)) {
                    j.engine_errors = std::min(j.engine_errors + 1, 1000000);
                    j.error = e->error.message();
                    events.push_back({{"id", it->first}, {"type", "error"}, {"message", j.error}});
                } else if (lt::alert_cast<lt::storage_moved_alert>(a)) {
                    j.moving = false;
                    release(j.paths); j.paths = std::move(j.moving_paths);
                    for (auto const& path : j.paths) path_owners[path] = it->first;
                    events.push_back({{"id", it->first}, {"type", "moved"}, {"path", j.handle.status().save_path}});
                } else if (auto e = lt::alert_cast<lt::storage_moved_failed_alert>(a)) {
                    j.moving = false;
                    release(j.moving_paths); j.moving_paths.clear();
                    for (auto const& path : j.paths) path_owners[path] = it->first;
                    events.push_back({{"id", it->first}, {"type", "error"}, {"message", e->error.message()}});
                }
            } catch (std::exception const& e) {
                j.engine_errors = std::min(j.engine_errors + 1, 1000000);
                j.handle.pause(); j.error = e.what();
                events.push_back({{"id", it->first}, {"type", "error"}, {"message", j.error}});
            }
        }
        if (retry_listen && listen_retries < 16 && session->listen_port() == 0) {
            ++listen_retries; session->reopen_network_sockets({});
        }
    }
    json call(json const& c) {
        auto op = c.at("op").get<std::string>();
        if (op == "init") {
            root = c.at("root");
            bool unclean = fs::exists(fs::u8path(root + "/unclean"));
            write_file(root + "/unclean", {'1'});
            return {{"version", LIBTORRENT_VERSION}, {"unclean", unclean}};
        }
        if (op == "clean") { fs::remove(fs::u8path(root + "/unclean")); return json::object(); }
        if (op == "inspect") {
            auto bytes = read_file(c.at("path"));
            auto p = lt::load_torrent_buffer(lt::span<char const>(bytes.data(), bytes.size()));
            return metadata(*p.ti);
        }
        if (op == "pathAvailable") return available(path_key(fs::u8path(c.at("path").get<std::string>())));
        if (op == "create") return create_metadata(c);
        if (op == "poll") {
            drain(); json states = json::array();
            if (session) session->post_torrent_updates(lt::torrent_handle::query_accurate_download_counters);
            for (auto& pair : jobs) {
                if (pair.second.importing || pair.second.removing || !pair.second.cached) continue;
                auto const& s = *pair.second.cached;
                if (!s.is_finished) pair.second.flushed = false;
                if (s.is_finished && !pair.second.flushed && !pair.second.flushing) {
                    pair.second.flushing = true; pair.second.handle.flush_cache();
                }
                bool ready = s.is_finished && pair.second.flushed;
                auto now = std::chrono::steady_clock::now();
                auto age_ms = std::chrono::duration_cast<std::chrono::milliseconds>(now - pair.second.cached_at).count();
                auto no_progress_ms = pair.second.payload_progress_at
                    ? std::chrono::duration_cast<std::chrono::milliseconds>(now - *pair.second.payload_progress_at).count() : 0;
                bool connected_without_payload = s.num_peers > 0 && s.download_payload_rate == 0 && no_progress_ms >= 10000;
                auto elapsed = age_ms / 1000;
                if (s.flags & lt::torrent_flags::paused) elapsed = 0;
                std::string state = "downloading";
                if (s.flags & lt::torrent_flags::paused) state = "paused";
                else if (s.state == lt::torrent_status::checking_files || s.state == lt::torrent_status::checking_resume_data) state = "checking";
                else if (!s.has_metadata) state = "metadata";
                else if (ready) state = "seeding";
                else if (s.is_finished) state = "checking";
                else if (s.download_payload_rate == 0 && (s.num_peers == 0 || connected_without_payload)) state = "stalled";
                if (s.errc) state = "failed";
                states.push_back({{"id", pair.first}, {"state", state}, {"wanted", s.total_wanted}, {"downloaded", s.total_wanted_done},
                    {"downloadSpeed", s.download_payload_rate}, {"uploadSpeed", s.upload_payload_rate}, {"uploaded", s.all_time_upload},
                    {"allDownloaded", s.all_time_download}, {"peers", s.num_peers}, {"seeds", s.num_seeds}, {"finished", ready},
                    {"activeSeconds", s.active_duration.count() + elapsed}, {"seedSeconds", s.finished_duration.count() + (s.is_finished ? elapsed : 0)},
                    {"verified", s.state != lt::torrent_status::checking_resume_data && s.state != lt::torrent_status::checking_files},
                    {"health", {{"payloadReceivedBytes", std::max<std::int64_t>(0, s.total_payload_download)},
                        {"failedPieceBytes", std::max<std::int64_t>(0, s.total_failed_bytes)}, {"redundantBytes", std::max<std::int64_t>(0, s.total_redundant_bytes)},
                        {"hashFailures", pair.second.hash_failures}, {"fileErrors", pair.second.file_errors}, {"engineErrors", pair.second.engine_errors},
                        {"metadataFailures", pair.second.metadata_failures}, {"checkpointErrors", pair.second.checkpoint_errors},
                        {"peers", std::max(0, s.num_peers)}, {"seeds", std::max(0, s.num_seeds)}, {"selectedReady", ready},
                        {"checking", state == "checking"}, {"metadata", !s.has_metadata},
                        {"statusAgeMs", age_ms}, {"noPayloadProgressMs", no_progress_ms},
                        {"checkpointAgeMs", pair.second.checkpoint_at ? json(std::chrono::duration_cast<std::chrono::milliseconds>(now - *pair.second.checkpoint_at).count()) : json(nullptr)},
                        {"checkpointPending", pair.second.pending_saves > 0}, {"connectedWithoutPayload", connected_without_payload},
                        {"distributedFullCopies", s.distributed_full_copies >= 0 ? json(s.distributed_full_copies) : json(nullptr)},
                        {"distributedFraction", s.distributed_fraction >= 0 ? json(s.distributed_fraction) : json(nullptr)},
                        {"incomingObserved", s.has_incoming}, {"downloadLimitBps", std::max(0, s.download_limit)},
                        {"uploadLimitBps", std::max(0, s.upload_limit)}, {"sessionDownloadLimitBps", session_download_limit},
                        {"sessionUploadLimitBps", session_upload_limit}, {"connectionLimit", std::max(0, s.connections_limit)},
                        {"sessionConnectionLimit", session_connection_limit}, {"alertDrops", alert_drops},
                        {"downBandwidthQueue", std::max(0, s.down_bandwidth_queue)}, {"upBandwidthQueue", std::max(0, s.up_bandwidth_queue)},
                        {"connectCandidates", std::max(0, s.connect_candidates)}, {"announcingToDht", s.announcing_to_dht}}},
                    {"error", s.errc ? s.errc.message() : pair.second.error}});
            }
            json out = {{"states", states}, {"events", events}}; events.clear(); return out;
        }
        if (op == "add") {
            auto id = c.at("id").get<std::string>();
            if (jobs.count(id)) throw std::runtime_error("Torrent already loaded");
            lt::add_torrent_params p;
            auto resume = root + "/" + id + ".resume";
            auto metapath = root + "/" + id + ".torrent";
            if (c.value("restore", false) && fs::exists(fs::u8path(resume))) {
                try { p = lt::read_resume_data(read_file(resume)); } catch (...) { p = {}; }
            }
            auto source = c.at("source").get<std::string>();
            if (!p.ti) {
                if (source.rfind("magnet:", 0) == 0) p = lt::parse_magnet_uri(source);
                else { auto b = read_file(source); p = lt::load_torrent_buffer(lt::span<char const>(b.data(), b.size())); }
            }
            if (p.ti) metadata(*p.ti);
            auto h = p.ti ? p.ti->info_hashes() : p.info_hashes;
            for (auto const& pair : jobs) {
                if (pair.second.removing) continue;
                auto other = pair.second.handle.info_hashes();
                if ((h.has_v1() && other.has_v1() && h.v1 == other.v1) || (h.has_v2() && other.has_v2() && h.v2 == other.v2))
                    throw std::runtime_error("This torrent is already in Fetchrail");
            }
            bool importing = c.value("importing", false);
            p.save_path = c.at("destination");
            p.flags &= ~lt::torrent_flags::auto_managed;
            p.flags |= lt::torrent_flags::paused;
            if (importing) { p.flags |= lt::torrent_flags::upload_mode | lt::torrent_flags::default_dont_download; }
            else { p.flags &= ~(lt::torrent_flags::upload_mode | lt::torrent_flags::default_dont_download); }
            if (c.contains("priorities")) { p.file_priorities.clear(); for (auto const& v : c["priorities"]) p.file_priorities.push_back(lt::download_priority_t(v.get<int>())); }
            if (p.ti) {
                bool restoring = c.value("restore", false);
                bool keep_cache = restoring && fs::exists(fs::u8path(metapath));
                if (keep_cache) {
                    try { auto bytes = read_file(metapath); lt::load_torrent_buffer(lt::span<char const>(bytes.data(), bytes.size())); }
                    catch (...) { keep_cache = false; }
                }
                if (!keep_cache) {
                    auto cached = p;
                    // Resume trees can be sparse or contain only wanted files.
                    // They belong in .resume, never as incomplete v2 piece layers.
                    if (restoring) { cached.merkle_trees.clear(); cached.merkle_tree_mask.clear(); cached.verified_leaf_hashes.clear(); }
                    write_file(metapath, lt::write_torrent_file_buf(cached, lt::write_flags::allow_missing_piece_layer));
                }
            }
            auto handle = get_session(c.value("config", json::object())).add_torrent(p);
            jobs.emplace(id, Job{handle, importing, resume, metapath});
            if (c.value("restore", false) && fs::exists(fs::u8path(resume))) {
                try { lt::read_resume_data(read_file(resume)); jobs.at(id).saved_checkpoint = true; }
                catch (...) { jobs.at(id).checkpoint_error = "Previous resume checkpoint is invalid; full verification required"; }
            }
            owners.emplace(handle, id);
            try { if (p.ti && !importing) jobs.at(id).paths = claim(id, p.save_path, metadata(*p.ti)); }
            catch (...) { session->remove_torrent(handle); owners.erase(handle); jobs.erase(id); throw; }
            if (importing || c.value("start", false)) handle.resume();
            return {{"hashes", hashes(handle.info_hashes())}, {"metadata", p.ti ? metadata(*p.ti) : json(nullptr)}};
        }
        if (op == "configure") {
            if (!session) return json::object();
            auto requested = c.value("listenInterfaces", "0.0.0.0:0,[::]:0");
            if (requested != listen_request) { listen_request = requested; listen_retries = 0; }
            auto p = network_settings(c);
            session_connection_limit = std::max(0, c.value("connections", 500));
            session_download_limit = std::max(0, c.value("downloadLimit", 0));
            session_upload_limit = std::max(0, c.value("uploadLimit", 0));
            p.set_int(lt::settings_pack::download_rate_limit, session_download_limit);
            p.set_int(lt::settings_pack::upload_rate_limit, session_upload_limit);
            session->apply_settings(p); return json::object();
        }
        if (op == "checkpoint") {
            auto done = [&] { for (auto const& pair : jobs) if (pair.second.pending_saves) return false; return true; };
            auto blocking = c.value("wait", false);
            bool pending = !done();
            if (session && blocking && pending) {
                wait(done);
                for (auto const& pair : jobs) if (!pair.second.checkpoint_error.empty())
                    throw std::runtime_error("Pending torrent checkpoint failed: " + pair.second.checkpoint_error);
            }
            for (auto& pair : jobs) if (!pair.second.importing && !pair.second.removing && !pair.second.pending_saves) save(pair.second, !blocking);
            if (session && blocking) {
                wait(done);
                for (auto const& pair : jobs) if (!pair.second.checkpoint_error.empty())
                    throw std::runtime_error("Torrent checkpoint failed for " + pair.first + ": " + pair.second.checkpoint_error);
            }
            return json::object();
        }
        auto id = c.at("id").get<std::string>();
        if (op == "remove" && !jobs.count(id)) return json::object();
        auto& j = job(id); auto h = j.handle;
        if (j.removing && op != "remove") throw std::runtime_error("Torrent removal is pending. Retry removal.");
        if (op == "pause") { h.pause(); save(j); }
        else if (op == "resume") { j.error.clear(); h.resume(); }
        else if (op == "recheck") { j.flushed = false; h.force_recheck(); }
        else if (op == "limit") { h.set_download_limit(c.value("downloadLimit", 0)); h.set_upload_limit(c.value("uploadLimit", 0)); }
        else if (op == "sequential") { if (c.at("enabled").get<bool>()) h.set_flags(lt::torrent_flags::sequential_download); else h.unset_flags(lt::torrent_flags::sequential_download); }
        else if (op == "priorities") {
            auto ti = h.torrent_file(); if (!ti) throw std::runtime_error("Metadata is not ready");
            std::vector<lt::download_priority_t> priorities; for (auto const& v : c.at("priorities")) priorities.push_back(lt::download_priority_t(v.get<int>()));
            if (priorities.size() != size_t(ti->num_files())) throw std::runtime_error("File selection does not match torrent");
            j.flushed = false;
            h.prioritize_files(priorities);
        } else if (op == "move") {
            if (j.moving) throw std::runtime_error("Storage is already moving");
            j.moving_paths = claim(id, c.at("path"), metadata(*h.torrent_file()));
            j.moving = true; h.move_storage(c.at("path"));
        }
        else if (op == "announce") { h.force_reannounce(); h.force_dht_announce(); }
        else if (op == "tracker") {
            lt::announce_entry entry(c.at("url").get<std::string>());
            auto scheme = entry.url.substr(0, entry.url.find(':'));
            if (scheme != "http" && scheme != "https" && scheme != "udp") throw std::runtime_error("Tracker must use HTTP, HTTPS or UDP");
            h.add_tracker(entry); save(j);
        } else if (op == "peer") {
            auto port = c.at("port").get<int>(); if (port < 1 || port > 65535) throw std::runtime_error("Peer port must be 1–65535");
            h.connect_peer({lt::make_address(c.at("address").get<std::string>()), static_cast<unsigned short>(port)});
        }
        else if (op == "removeTracker") {
            auto trackers = h.trackers(); auto url = c.at("url").get<std::string>();
            trackers.erase(std::remove_if(trackers.begin(), trackers.end(), [&](auto const& tracker) { return tracker.url == url; }), trackers.end());
            h.replace_trackers(trackers); save(j);
        }
        else if (op == "remove") {
            if (!j.removing) {
                h.pause();
                wait([&] { return j.pending_saves == 0; });
                j.removing = true; j.flushed = false; j.flushing = true;
                session->remove_torrent(h);
            }
            // 2.1 emits torrent_removed_alert after async_stop_torrent closes storage.
            wait([&] { return j.removed; });
            release(j.paths); release(j.moving_paths);
            owners.erase(h); jobs.erase(id);
        }
        else if (op == "details") {
            if (j.importing && !j.error.empty()) throw std::runtime_error(j.error);
            json out = {{"metadata", nullptr}, {"peers", json::array()}, {"trackers", json::array()}, {"port", session->listen_port()}, {"moving", j.moving},
                {"sequential", bool(h.flags() & lt::torrent_flags::sequential_download)}, {"downloadLimit", h.download_limit()}};
            auto view = c.value("view", "all");
            if (view == "activity" || view == "all") {
                out["activity"] = session_activity;
                for (auto const& entry : j.activity) out["activity"].push_back(entry);
            }
            auto ti = h.torrent_file();
            if (ti && (view == "all" || view == "files")) {
                auto m = metadata(*ti); auto priorities = h.get_file_priorities(); std::vector<std::int64_t> progress;
                h.file_progress(progress, lt::torrent_handle::piece_granularity);
                for (auto& f : m["files"]) { int i = f["index"]; f["priority"] = int(static_cast<std::uint8_t>(priorities[i])); f["downloaded"] = progress[i]; }
                out["metadata"] = m;
            }
            std::vector<lt::peer_info> peers; if (view == "all" || view == "peers") h.get_peer_info(peers);
            for (auto const& p : peers) out["peers"].push_back({{"address", p.remote_endpoint().address().to_string()}, {"port", p.remote_endpoint().port()}, {"client", p.client}, {"downloadSpeed", p.payload_down_speed}, {"uploadSpeed", p.payload_up_speed}, {"progress", p.progress}});
            for (auto const& t : (view == "all" || view == "trackers" ? h.trackers() : std::vector<lt::announce_entry>{})) {
                std::string error; int failures = 0, complete = -1, incomplete = -1;
                for (auto const& endpoint : t.endpoints) for (auto const& info : endpoint.info_hashes) {
                    if (info.last_error) error = info.last_error.message();
                    if (!info.message.empty()) error = info.message;
                    failures = std::max(failures, int(info.fails));
                    complete = std::max(complete, info.scrape_complete); incomplete = std::max(incomplete, info.scrape_incomplete);
                }
                out["trackers"].push_back({{"url", t.url}, {"tier", t.tier}, {"verified", t.verified}, {"error", error}, {"failures", failures}, {"seeds", complete}, {"peers", incomplete}});
            }
            return out;
        } else throw std::runtime_error("Unknown torrent command");
        return json::object();
    }
};

extern "C" void* fr_torrent_new() noexcept { try { return new Engine(); } catch (...) { return nullptr; } }
extern "C" void fr_torrent_drop(void* ptr) noexcept { delete static_cast<Engine*>(ptr); }
extern "C" void fr_torrent_free(char* ptr) noexcept { std::free(ptr); }
template<class Work> static char* respond(Work work) noexcept {
    try {
        std::string output;
        try { output = json({{"ok", work()}}).dump(); }
        catch (std::exception const& e) { output = json({{"error", e.what()}}).dump(); }
        catch (...) { output = "{\"error\":\"Native torrent engine failed\"}"; }
        auto result = static_cast<char*>(std::malloc(output.size() + 1));
        if (result) std::memcpy(result, output.c_str(), output.size() + 1);
        return result;
    } catch (...) { return nullptr; }
}
extern "C" char* fr_torrent_call(void* ptr, char const* input) noexcept {
    return respond([&] { return static_cast<Engine*>(ptr)->call(json::parse(input)); });
}
extern "C" char* fr_torrent_call_cooperative(void* ptr, char const* input, void (*yield)(void*), void* context) noexcept {
    return respond([&] {
        auto& engine = *static_cast<Engine*>(ptr);
        struct Restore {
            Engine& engine;
            void (*callback)(void*);
            void* context;
            ~Restore() { engine.yield_control = callback; engine.yield_context = context; }
        } restore{engine, engine.yield_control, engine.yield_context};
        engine.yield_control = yield; engine.yield_context = context;
        return engine.call(json::parse(input));
    });
}
extern "C" char* fr_torrent_create(char const* input, CreationProgress progress, void* context) noexcept {
    return respond([&] { return create_metadata(json::parse(input), progress, context); });
}
