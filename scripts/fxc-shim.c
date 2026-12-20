// Minimal HLSL shader compiler shim using Windows' built-in d3dcompiler_47.dll.
// Supports both /Fo (raw .cso) and /Fh + /Vn (C header byte array used by gpui 0.2.2).
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct ID3DBlob ID3DBlob;
typedef struct ID3DBlobVtbl {
    HRESULT (STDMETHODCALLTYPE *QueryInterface)(ID3DBlob*, const void*, void**);
    ULONG   (STDMETHODCALLTYPE *AddRef)(ID3DBlob*);
    ULONG   (STDMETHODCALLTYPE *Release)(ID3DBlob*);
    void*   (STDMETHODCALLTYPE *GetBufferPointer)(ID3DBlob*);
    SIZE_T  (STDMETHODCALLTYPE *GetBufferSize)(ID3DBlob*);
} ID3DBlobVtbl;
struct ID3DBlob { const ID3DBlobVtbl* lpVtbl; };

typedef HRESULT (WINAPI *PFN_D3DCompileFromFile)(
    LPCWSTR pFileName,
    const void* pDefines,
    void* pInclude,
    LPCSTR pEntrypoint,
    LPCSTR pTarget,
    UINT Flags1,
    UINT Flags2,
    ID3DBlob** ppCode,
    ID3DBlob** ppErrorMsgs
);

#define D3D_COMPILE_STANDARD_FILE_INCLUDE ((void*)(UINT_PTR)1)
#define D3DCOMPILE_DEBUG              (1 << 0)
#define D3DCOMPILE_SKIP_OPTIMIZATION  (1 << 2)
#define D3DCOMPILE_OPTIMIZATION_LEVEL3 ((1 << 14) | (1 << 15))

int main(int argc, char** argv) {
    const char* target = NULL;
    const char* entry = NULL;
    const char* out_obj = NULL;
    const char* out_hdr = NULL;
    const char* var_name = "g_main";
    const char* input = NULL;
    UINT flags = 0;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "/nologo") == 0) continue;
        else if (strcmp(argv[i], "/T") == 0 && i + 1 < argc) target = argv[++i];
        else if (strcmp(argv[i], "/E") == 0 && i + 1 < argc) entry = argv[++i];
        else if (strcmp(argv[i], "/Fo") == 0 && i + 1 < argc) out_obj = argv[++i];
        else if (strcmp(argv[i], "/Fh") == 0 && i + 1 < argc) out_hdr = argv[++i];
        else if (strcmp(argv[i], "/Vn") == 0 && i + 1 < argc) var_name = argv[++i];
        else if (strcmp(argv[i], "/Od") == 0) flags |= D3DCOMPILE_SKIP_OPTIMIZATION;
        else if (strcmp(argv[i], "/Zi") == 0) flags |= D3DCOMPILE_DEBUG;
        else if (strcmp(argv[i], "/O3") == 0) flags |= D3DCOMPILE_OPTIMIZATION_LEVEL3;
        else if (argv[i][0] != '/') input = argv[i];
    }

    if (!target || !entry || (!out_obj && !out_hdr) || !input) {
        fprintf(stderr, "fxc-shim: missing required args\n");
        return 1;
    }

    HMODULE dll = LoadLibraryA("d3dcompiler_47.dll");
    if (!dll) {
        fprintf(stderr, "fxc-shim: failed to load d3dcompiler_47.dll\n");
        return 1;
    }
    PFN_D3DCompileFromFile compile_fn =
        (PFN_D3DCompileFromFile)(void*)GetProcAddress(dll, "D3DCompileFromFile");
    if (!compile_fn) {
        fprintf(stderr, "fxc-shim: D3DCompileFromFile not found\n");
        return 1;
    }

    int wlen = MultiByteToWideChar(CP_UTF8, 0, input, -1, NULL, 0);
    wchar_t* winput = (wchar_t*)malloc((size_t)wlen * sizeof(wchar_t));
    MultiByteToWideChar(CP_UTF8, 0, input, -1, winput, wlen);

    ID3DBlob* code = NULL;
    ID3DBlob* errors = NULL;
    HRESULT hr = compile_fn(
        winput, NULL, D3D_COMPILE_STANDARD_FILE_INCLUDE,
        entry, target, flags, 0, &code, &errors
    );
    free(winput);

    if (FAILED(hr)) {
        if (errors) {
            fwrite(errors->lpVtbl->GetBufferPointer(errors), 1,
                   errors->lpVtbl->GetBufferSize(errors), stderr);
            errors->lpVtbl->Release(errors);
        }
        fprintf(stderr, "fxc-shim: D3DCompileFromFile failed (0x%08lx)\n", (unsigned long)hr);
        return 1;
    }
    if (errors) errors->lpVtbl->Release(errors);

    const unsigned char* bytes = (const unsigned char*)code->lpVtbl->GetBufferPointer(code);
    SIZE_T size = code->lpVtbl->GetBufferSize(code);

    if (out_obj) {
        FILE* f = fopen(out_obj, "wb");
        if (!f) { code->lpVtbl->Release(code); return 1; }
        fwrite(bytes, 1, size, f);
        fclose(f);
    }
    if (out_hdr) {
        FILE* f = fopen(out_hdr, "wb");
        if (!f) { code->lpVtbl->Release(code); return 1; }
        fprintf(f, "const BYTE %s[] =\n{\n", var_name);
        for (SIZE_T i = 0; i < size; i++) {
            fprintf(f, "%s%3u%s", (i % 16 == 0) ? "    " : " ", (unsigned)bytes[i], (i + 1 < size) ? "," : "");
            if (i % 16 == 15 || i + 1 == size) fprintf(f, "\n");
        }
        fprintf(f, "};\n");
        fclose(f);
    }

    code->lpVtbl->Release(code);
    return 0;
}
