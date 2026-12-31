#include "menu.h"
#include <winrt/Windows.Data.Json.h>
#include <winrt/Windows.Foundation.Collections.h>
#include <algorithm>
#include <memory>

extern "C" IMAGE_DOS_HEADER __ImageBase;
namespace {
using namespace winrt;
using std::wstring;
using std::vector;
struct Action { const wchar_t* id; const wchar_t* title; bool pack; };
constexpr Action actions[] = {
    {L"open", L"用 Pressa 打开", false},
    {L"extract", L"智能解压到此处", false},
    {L"test", L"测试归档完整性", false},
    {L"compress-zip", L"压缩为 ZIP", true},
    {L"compress-7z", L"压缩为 7Z", true},
};

wstring module_path() {
    wchar_t path[32768];
    auto n = GetModuleFileNameW(reinterpret_cast<HMODULE>(&__ImageBase),path,std::size(path));
    if (!n || n == std::size(path)) throw_last_error();
    return wstring(path,n);
}

wstring executable() {
    auto file = module_path();
    return file.substr(0,file.rfind(L'\\')+1) + L"pinezip.exe";
}

struct Config {
    vector<unsigned> order{0,1,2,3,4};
    vector<wstring> extensions{L"zip",L"7z",L"tar",L"gz",L"tgz",L"rar",L"iso",L"pze"};

    // Read only the small per-user snapshot written by ShellConfig::save.
    Config() {
        wchar_t base[32768];
        auto n = GetEnvironmentVariableW(L"LOCALAPPDATA", base, std::size(base));
        if (!n || n >= std::size(base)) return;
        wstring path = wstring(base,n) + L"\\PineZip\\shell-config.json";
        file_handle f(CreateFileW(path.c_str(),GENERIC_READ,FILE_SHARE_READ|FILE_SHARE_WRITE|FILE_SHARE_DELETE,
                             nullptr,OPEN_EXISTING,FILE_FLAG_OPEN_REPARSE_POINT,nullptr));
        if (!f) return;
        std::string bytes(65537,0);
        DWORD read{};
        if (!ReadFile(f.get(),bytes.data(),static_cast<DWORD>(bytes.size()),&read,nullptr)
            || read == bytes.size()) throw hresult_invalid_argument();
        bytes.resize(read);
        auto json = Windows::Data::Json::JsonObject::Parse(to_hstring(bytes));
        order.clear();
        extensions.clear();
        for (auto value : json.GetNamedArray(L"commands")) {
            auto id = value.GetString();
            for (unsigned i=0; i<std::size(actions); ++i)
                if (id == actions[i].id && std::find(order.begin(),order.end(),i)==order.end())
                    order.push_back(i);
        }
        for (auto value : json.GetNamedArray(L"extensions")) {
            wstring ext(value.GetString());
            auto start = ext.find_first_not_of(L". \r\n\t");
            if (start == ext.npos) continue;
            ext = ext.substr(start,ext.find_last_not_of(L" \r\n\t")-start+1);
            if (ext.size() <= 16) extensions.push_back(ext);
        }
    }
};

using Snapshot = std::shared_ptr<const Config>;
constexpr unsigned root = 5;
struct Selection {
    vector<wstring> paths;
    bool archives = true;
    Selection(IShellItemArray* items, const Config& config) {
        DWORD count{};
        if (!items || FAILED(items->GetCount(&count)) || !count || count > 8192) return;
        for (DWORD i=0; i<count; ++i) {
            com_ptr<IShellItem> item;
            check_hresult(items->GetItemAt(i,item.put()));
            PWSTR raw{};
            check_hresult(item->GetDisplayName(SIGDN_FILESYSPATH,&raw));
            std::unique_ptr<wchar_t,decltype(&CoTaskMemFree)> path(raw,CoTaskMemFree);
            paths.emplace_back(path.get());
            if (!archives) continue;
            const auto ext = PathFindExtensionW(path.get());
            archives = *ext && std::any_of(config.extensions.begin(),config.extensions.end(),
                    [ext](const wstring& candidate){ return !_wcsicmp(ext+1,candidate.c_str()); });
            if (archives) {
                SFGAOF attrs{};
                if (SUCCEEDED(item->GetAttributes(SFGAO_FOLDER|SFGAO_STREAM,&attrs))
                    && (attrs&SFGAO_FOLDER) && !(attrs&SFGAO_STREAM)) archives=false;
            }
        }
    }
    bool allows(unsigned index) const {
        return !paths.empty() && (actions[index].pack || (archives && (index!=0 || paths.size()==1)));
    }
};

struct Command : implements<Command,IExplorerCommand> {
    Snapshot cfg;
    unsigned index;
    Command(Snapshot config,unsigned i) : cfg(std::move(config)),index(i) {}
    HRESULT STDMETHODCALLTYPE GetTitle(IShellItemArray*,PWSTR* result) noexcept override {
        if (!result) return E_POINTER;
        return SHStrDupW(index==root ? L"Pressa" : actions[index].title,result);
    }
    HRESULT STDMETHODCALLTYPE GetIcon(IShellItemArray*,PWSTR* result) noexcept override try {
        if (!result) return E_POINTER;
        return SHStrDupW((module_path()+L",-101").c_str(),result);
    } catch (...) {return to_hresult();}
    HRESULT STDMETHODCALLTYPE GetToolTip(IShellItemArray*,PWSTR* result) noexcept override {
        if (result) *result=nullptr;
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE GetCanonicalName(GUID* id) noexcept override {
        if (!id) return E_POINTER;
        *id=menu_id;
        if(index!=root) id->Data1+=index+1;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetState(IShellItemArray* items,BOOL,EXPCMDSTATE* state) noexcept override {
        if (!state) return E_POINTER;
        *state=ECS_HIDDEN;
        try {
            Selection selected(items,*cfg);
            bool enabled = index==root
                ? std::any_of(cfg->order.begin(),cfg->order.end(),[&](unsigned i){return selected.allows(i);})
                : selected.allows(index);
            if (enabled) *state=ECS_ENABLED;
        } catch (...) { /* Non-filesystem Shell objects have no usable path. */ }
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Invoke(IShellItemArray* items,IBindCtx*) noexcept override try {
        if (index==root) return E_NOTIMPL;
        Selection selected(items,*cfg);
        if (!selected.allows(index)) return E_INVALIDARG;
        auto exe=executable();
        auto line=command_line(exe,actions[index].id,selected.paths);
        STARTUPINFOW si{sizeof(si)};
        PROCESS_INFORMATION pi{};
        if (!CreateProcessW(exe.c_str(),line.data(),nullptr,nullptr,FALSE,0,nullptr,nullptr,&si,&pi))
            return HRESULT_FROM_WIN32(GetLastError());
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        return S_OK;
    } catch (...) {return to_hresult();}
    HRESULT STDMETHODCALLTYPE GetFlags(EXPCMDFLAGS* flags) noexcept override {
        if(!flags) return E_POINTER;
        *flags=index==root ? ECF_HASSUBCOMMANDS : ECF_DEFAULT;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE EnumSubCommands(IEnumExplorerCommand**) noexcept override;
};

struct Entries : implements<Entries,IEnumExplorerCommand> {
    Snapshot cfg;
    size_t pos;
    Entries(Snapshot c, size_t p):cfg(std::move(c)),pos(p){}
    HRESULT STDMETHODCALLTYPE Next(ULONG count,IExplorerCommand** out,ULONG* fetched) noexcept override try {
        if(!out || (!fetched && count!=1)) return E_POINTER;
        if(fetched) *fetched=0;
        auto n=std::min<size_t>(count,cfg->order.size()-pos);
        vector<com_ptr<Command>> commands;
        for(size_t i=0;i<n;++i) commands.push_back(make_self<Command>(cfg,cfg->order[pos+i]));
        for(size_t i=0;i<n;++i) out[i]=commands[i].detach();
        pos+=n;
        if(fetched) *fetched=static_cast<ULONG>(n);
        return n==count ? S_OK:S_FALSE;
    } catch (...) {return to_hresult();}
    HRESULT STDMETHODCALLTYPE Skip(ULONG count) noexcept override {
        auto n=std::min<size_t>(count,cfg->order.size()-pos);
        pos+=n;
        return n==count ? S_OK:S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE Reset() noexcept override { pos=0;return S_OK; }
    HRESULT STDMETHODCALLTYPE Clone(IEnumExplorerCommand** out) noexcept override try {
        if(!out) return E_POINTER;
        *out=make_self<Entries>(cfg,pos).detach();
        return S_OK;
    } catch (...) {return to_hresult();}
};
HRESULT Command::EnumSubCommands(IEnumExplorerCommand** out) noexcept try {
    if(!out) return E_POINTER;
    *out=nullptr;
    if(index!=root) return E_NOTIMPL;
    *out=make_self<Entries>(cfg,0).detach();
    return S_OK;
} catch (...) {return to_hresult();}

struct Factory : implements<Factory,IClassFactory> {
    HRESULT STDMETHODCALLTYPE CreateInstance(IUnknown* outer,REFIID iid,void** result) noexcept override try {
        if(!result) return E_POINTER;
        *result=nullptr;
        if(outer) return CLASS_E_NOAGGREGATION;
        return make_self<Command>(std::make_shared<Config>(),root)->QueryInterface(iid,result);
    } catch (...) {return to_hresult();}
    HRESULT STDMETHODCALLTYPE LockServer(BOOL lock) noexcept override {
        if(lock) ++get_module_lock(); else --get_module_lock();
        return S_OK;
    }
};
}

extern "C" HRESULT WINAPI DllGetClassObject(REFCLSID cls,REFIID iid,void** result) try {
    if(!result) return E_POINTER;
    *result=nullptr;
    if(cls!=menu_id) return CLASS_E_CLASSNOTAVAILABLE;
    return winrt::make_self<Factory>()->QueryInterface(iid,result);
} catch (...) {return winrt::to_hresult();}

extern "C" HRESULT WINAPI DllCanUnloadNow() {
    if (winrt::get_module_lock()) return S_FALSE;
    winrt::clear_factory_cache();
    return S_OK;
}
