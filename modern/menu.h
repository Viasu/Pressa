#pragma once
#include <windows.h>
#include <shlobj.h>
#include <shlwapi.h>
#include <winrt/base.h>
#include <string>
#include <vector>

inline constexpr GUID menu_id{0xf0a45b31, 0x39a4, 0x4a91, {0xa4,0x4b,0xcc,0x31,0x1a,0x36,0x2e,0x01}};

// The executable and verbs come from trusted constants. File paths are data,
// never passed to a shell. Quote a trailing backslash twice before the quote.
inline std::wstring command_line(const std::wstring& exe, const wchar_t* verb,
                                 const std::vector<std::wstring>& paths) {
    std::wstring line = L"\"" + exe + L"\" --shell " + verb;
    if (paths.empty()) throw winrt::hresult_invalid_argument();
    for (const auto& path : paths) {
        if (path.empty() || path.find_first_of(L"\"\n\r") != path.npos)
            throw winrt::hresult_invalid_argument();
        line += L" \"";
        line += path;
        line.append(path.size() - (path.find_last_not_of(L'\\') + 1), L'\\');
        line += L'"';
        if (line.size() >= 32767) winrt::throw_hresult(HRESULT_FROM_WIN32(ERROR_FILENAME_EXCED_RANGE));
    }
    return line;
}
