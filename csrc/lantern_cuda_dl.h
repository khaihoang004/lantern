#ifndef LANTERN_CUDA_DL_H
#define LANTERN_CUDA_DL_H

#ifdef _WIN32
#include <windows.h>
#else
#include <dlfcn.h>
#endif
#include <stddef.h>
#include <stdint.h>
#include <string.h>

/* Tell FFmpeg's libavutil/hwcontext_cuda.h that CUDA typedefs are provided. */
#ifndef CUDA_VERSION
#define CUDA_VERSION 12000
#endif

typedef int CUresult;
typedef int CUdevice;
typedef struct CUctx_st* CUcontext;
typedef struct CUstream_st* CUstream;
typedef struct CUarray_st* CUarray;
typedef struct CUevent_st* CUevent;
typedef struct CUgraphicsResource_st* CUgraphicsResource;
typedef struct CUmod_st* CUmodule;
typedef struct CUfunc_st* CUfunction;
typedef uintptr_t CUdeviceptr;
typedef unsigned long long CUtexObject;

#define CUDA_SUCCESS 0
#define CU_EVENT_DEFAULT 0x0
#define CU_EVENT_DISABLE_TIMING 0x2

typedef enum CUarray_format_enum {
    CU_AD_FORMAT_UNSIGNED_INT8 = 0x01,
    CU_AD_FORMAT_UNSIGNED_INT16 = 0x02,
    CU_AD_FORMAT_UNSIGNED_INT32 = 0x03
} CUarray_format;

typedef enum CUresourcetype_enum {
    CU_RESOURCE_TYPE_ARRAY = 0x00,
    CU_RESOURCE_TYPE_MIPMAPPED_ARRAY = 0x01,
    CU_RESOURCE_TYPE_LINEAR = 0x02,
    CU_RESOURCE_TYPE_PITCH2D = 0x03
} CUresourcetype;

typedef enum CUaddress_mode_enum {
    CU_TR_ADDRESS_MODE_WRAP = 0,
    CU_TR_ADDRESS_MODE_CLAMP = 1,
    CU_TR_ADDRESS_MODE_MIRROR = 2,
    CU_TR_ADDRESS_MODE_BORDER = 3
} CUaddress_mode;

typedef enum CUfilter_mode_enum {
    CU_TR_FILTER_MODE_POINT = 0,
    CU_TR_FILTER_MODE_LINEAR = 1
} CUfilter_mode;

#define CU_TRSF_NORMALIZED_COORDINATES 0x02

typedef struct CUDA_ARRAY_DESCRIPTOR_st {
    size_t Width;
    size_t Height;
    CUarray_format Format;
    unsigned int NumChannels;
} CUDA_ARRAY_DESCRIPTOR;

typedef struct CUDA_ARRAY3D_DESCRIPTOR_st {
    size_t Width;
    size_t Height;
    size_t Depth;
    CUarray_format Format;
    unsigned int NumChannels;
    unsigned int Flags;
} CUDA_ARRAY3D_DESCRIPTOR;

typedef struct CUDA_RESOURCE_DESC_st {
    CUresourcetype resType;
    union {
        struct {
            CUarray hArray;
        } array;
        struct {
            void* hMipmappedArray;
        } mipmap;
        struct {
            CUdeviceptr devPtr;
            int format;
            unsigned int numChannels;
            size_t sizeInBytes;
        } linear;
        struct {
            CUdeviceptr devPtr;
            int format;
            unsigned int numChannels;
            size_t width;
            size_t height;
            size_t pitchInBytes;
        } pitch2D;
        struct {
            int reserved[32];
        } reserved;
    } res;
    unsigned int flags;
} CUDA_RESOURCE_DESC;

typedef struct CUDA_TEXTURE_DESC_st {
    CUaddress_mode addressMode[3];
    CUfilter_mode filterMode;
    unsigned int flags;
    unsigned int maxAnisotropy;
    CUfilter_mode mipmapFilterMode;
    float mipmapLevelBias;
    float minMipmapLevelClamp;
    float maxMipmapLevelClamp;
    float borderColor[4];
    int reserved[12];
} CUDA_TEXTURE_DESC;

typedef enum CUmemorytype_enum {
    CU_MEMORYTYPE_HOST = 0x01,
    CU_MEMORYTYPE_DEVICE = 0x02,
    CU_MEMORYTYPE_ARRAY = 0x03,
    CU_MEMORYTYPE_UNIFIED = 0x04
} CUmemorytype;

typedef enum CUgraphicsRegisterFlags_enum {
    CU_GRAPHICS_REGISTER_FLAGS_NONE = 0x00,
    CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY = 0x01,
    CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD = 0x02
} CUgraphicsRegisterFlags;

typedef struct CUDA_MEMCPY2D_st {
    size_t srcXInBytes;
    size_t srcY;
    CUmemorytype srcMemoryType;
    const void* srcHost;
    CUdeviceptr srcDevice;
    CUarray srcArray;
    size_t srcPitch;

    size_t dstXInBytes;
    size_t dstY;
    CUmemorytype dstMemoryType;
    void* dstHost;
    CUdeviceptr dstDevice;
    CUarray dstArray;
    size_t dstPitch;

    size_t WidthInBytes;
    size_t Height;
} CUDA_MEMCPY2D;

typedef CUresult (*PFN_cuInit)(unsigned int flags);
typedef CUresult (*PFN_cuDeviceGet)(CUdevice* device, int ordinal);
typedef CUresult (*PFN_cuCtxPushCurrent)(CUcontext ctx);
typedef CUresult (*PFN_cuCtxPopCurrent)(CUcontext* pctx);
typedef CUresult (*PFN_cuMemcpy2D)(const CUDA_MEMCPY2D* pCopy);
typedef CUresult (*PFN_cuMemcpy2DAsync)(const CUDA_MEMCPY2D* pCopy, CUstream hStream);
typedef CUresult (*PFN_cuStreamSynchronize)(CUstream hStream);
typedef CUresult (*PFN_cuMemAllocHost)(void** pp, size_t bytesize);
typedef CUresult (*PFN_cuMemFreeHost)(void* p);
typedef CUresult (*PFN_cuMemAlloc)(CUdeviceptr* dptr, size_t bytesize);
typedef CUresult (*PFN_cuMemFree)(CUdeviceptr dptr);
typedef CUresult (*PFN_cuModuleLoadData)(CUmodule* module, const void* image);
typedef CUresult (*PFN_cuModuleUnload)(CUmodule hmod);
typedef CUresult (*PFN_cuModuleGetFunction)(CUfunction* hfunc, CUmodule hmod, const char* name);
typedef CUresult (*PFN_cuLaunchKernel)(
    CUfunction f,
    unsigned int gridDimX,
    unsigned int gridDimY,
    unsigned int gridDimZ,
    unsigned int blockDimX,
    unsigned int blockDimY,
    unsigned int blockDimZ,
    unsigned int sharedMemBytes,
    CUstream hStream,
    void** kernelParams,
    void** extra
);
typedef CUresult (*PFN_cuGraphicsGLRegisterImage)(
    CUgraphicsResource* pCudaResource, unsigned int image, unsigned int target, unsigned int Flags
);
typedef CUresult (*PFN_cuGraphicsUnregisterResource)(CUgraphicsResource resource);
typedef CUresult (*PFN_cuGraphicsMapResources)(
    unsigned int count, CUgraphicsResource* resources, CUstream hStream
);
typedef CUresult (*PFN_cuGraphicsUnmapResources)(
    unsigned int count, CUgraphicsResource* resources, CUstream hStream
);
typedef CUresult (*PFN_cuGraphicsSubResourceGetMappedArray)(
    CUarray* pArray, CUgraphicsResource resource, unsigned int arrayIndex, unsigned int mipLevel
);
typedef CUresult (*PFN_cuTexObjectCreate)(
    CUtexObject* pTexObject, const CUDA_RESOURCE_DESC* pResDesc, const CUDA_TEXTURE_DESC* pTexDesc, const void* pResViewDesc
);
typedef CUresult (*PFN_cuTexObjectDestroy)(CUtexObject texObject);
typedef CUresult (*PFN_cuEventCreate)(CUevent* phEvent, unsigned int Flags);
typedef CUresult (*PFN_cuEventDestroy)(CUevent hEvent);
typedef CUresult (*PFN_cuEventRecord)(CUevent hEvent, CUstream hStream);
typedef CUresult (*PFN_cuEventSynchronize)(CUevent hEvent);
typedef CUresult (*PFN_cuStreamWaitEvent)(CUstream hStream, CUevent hEvent, unsigned int Flags);
typedef CUresult (*PFN_cuArrayCreate)(CUarray* pHandle, const CUDA_ARRAY_DESCRIPTOR* pAllocateArray);
typedef CUresult (*PFN_cuArrayDestroy)(CUarray hArray);

typedef struct LanternCudaApi {
    void* lib;
    int loaded;
    PFN_cuInit cuInit;
    PFN_cuDeviceGet cuDeviceGet;
    PFN_cuCtxPushCurrent cuCtxPushCurrent;
    PFN_cuCtxPopCurrent cuCtxPopCurrent;
    PFN_cuMemcpy2D cuMemcpy2D;
    PFN_cuMemcpy2DAsync cuMemcpy2DAsync;
    PFN_cuStreamSynchronize cuStreamSynchronize;
    PFN_cuMemAllocHost cuMemAllocHost;
    PFN_cuMemFreeHost cuMemFreeHost;
    PFN_cuMemAlloc cuMemAlloc;
    PFN_cuMemFree cuMemFree;
    PFN_cuModuleLoadData cuModuleLoadData;
    PFN_cuModuleUnload cuModuleUnload;
    PFN_cuModuleGetFunction cuModuleGetFunction;
    PFN_cuLaunchKernel cuLaunchKernel;
    PFN_cuGraphicsGLRegisterImage cuGraphicsGLRegisterImage;
    PFN_cuGraphicsUnregisterResource cuGraphicsUnregisterResource;
    PFN_cuGraphicsMapResources cuGraphicsMapResources;
    PFN_cuGraphicsUnmapResources cuGraphicsUnmapResources;
    PFN_cuGraphicsSubResourceGetMappedArray cuGraphicsSubResourceGetMappedArray;
    PFN_cuTexObjectCreate cuTexObjectCreate;
    PFN_cuTexObjectDestroy cuTexObjectDestroy;
    PFN_cuEventCreate cuEventCreate;
    PFN_cuEventDestroy cuEventDestroy;
    PFN_cuEventRecord cuEventRecord;
    PFN_cuEventSynchronize cuEventSynchronize;
    PFN_cuStreamWaitEvent cuStreamWaitEvent;
    PFN_cuArrayCreate cuArrayCreate;
    PFN_cuArrayDestroy cuArrayDestroy;
} LanternCudaApi;

static inline void* lantern_dyn_open(const char* name) {
#ifdef _WIN32
    return (void*)LoadLibraryA(name);
#else
    return dlopen(name, RTLD_LAZY | RTLD_LOCAL);
#endif
}

static inline void* lantern_dyn_sym(void* lib, const char* sym) {
#ifdef _WIN32
    return (void*)GetProcAddress((HMODULE)lib, sym);
#else
    return dlsym(lib, sym);
#endif
}

static inline void lantern_dyn_close(void* lib) {
    if (!lib) return;
#ifdef _WIN32
    FreeLibrary((HMODULE)lib);
#else
    dlclose(lib);
#endif
}

static inline int lantern_cuda_load(LanternCudaApi* api) {
    if (!api) return -1;
    if (api->loaded) return api->lib ? 0 : -1;
    memset(api, 0, sizeof(*api));
    api->loaded = 1;

#ifdef _WIN32
    void* lib = lantern_dyn_open("nvcuda.dll");
#else
    void* lib = lantern_dyn_open("libcuda.so.1");
    if (!lib) lib = lantern_dyn_open("libcuda.so");
#endif
    if (!lib) return -1;

    api->cuInit = (PFN_cuInit)lantern_dyn_sym(lib, "cuInit");
    api->cuDeviceGet = (PFN_cuDeviceGet)lantern_dyn_sym(lib, "cuDeviceGet");
    api->cuCtxPushCurrent = (PFN_cuCtxPushCurrent)lantern_dyn_sym(lib, "cuCtxPushCurrent_v2");
    if (!api->cuCtxPushCurrent) api->cuCtxPushCurrent = (PFN_cuCtxPushCurrent)lantern_dyn_sym(lib, "cuCtxPushCurrent");
    api->cuCtxPopCurrent = (PFN_cuCtxPopCurrent)lantern_dyn_sym(lib, "cuCtxPopCurrent_v2");
    if (!api->cuCtxPopCurrent) api->cuCtxPopCurrent = (PFN_cuCtxPopCurrent)lantern_dyn_sym(lib, "cuCtxPopCurrent");
    api->cuMemcpy2D = (PFN_cuMemcpy2D)lantern_dyn_sym(lib, "cuMemcpy2D_v2");
    if (!api->cuMemcpy2D) api->cuMemcpy2D = (PFN_cuMemcpy2D)lantern_dyn_sym(lib, "cuMemcpy2D");
    api->cuMemcpy2DAsync = (PFN_cuMemcpy2DAsync)lantern_dyn_sym(lib, "cuMemcpy2DAsync_v2");
    if (!api->cuMemcpy2DAsync) api->cuMemcpy2DAsync = (PFN_cuMemcpy2DAsync)lantern_dyn_sym(lib, "cuMemcpy2DAsync");
    api->cuStreamSynchronize = (PFN_cuStreamSynchronize)lantern_dyn_sym(lib, "cuStreamSynchronize");
    api->cuMemAllocHost = (PFN_cuMemAllocHost)lantern_dyn_sym(lib, "cuMemAllocHost_v2");
    if (!api->cuMemAllocHost) api->cuMemAllocHost = (PFN_cuMemAllocHost)lantern_dyn_sym(lib, "cuMemAllocHost");
    api->cuMemFreeHost = (PFN_cuMemFreeHost)lantern_dyn_sym(lib, "cuMemFreeHost");
    api->cuMemAlloc = (PFN_cuMemAlloc)lantern_dyn_sym(lib, "cuMemAlloc_v2");
    if (!api->cuMemAlloc) api->cuMemAlloc = (PFN_cuMemAlloc)lantern_dyn_sym(lib, "cuMemAlloc");
    api->cuMemFree = (PFN_cuMemFree)lantern_dyn_sym(lib, "cuMemFree_v2");
    if (!api->cuMemFree) api->cuMemFree = (PFN_cuMemFree)lantern_dyn_sym(lib, "cuMemFree");
    api->cuModuleLoadData = (PFN_cuModuleLoadData)lantern_dyn_sym(lib, "cuModuleLoadData");
    api->cuModuleUnload = (PFN_cuModuleUnload)lantern_dyn_sym(lib, "cuModuleUnload");
    api->cuModuleGetFunction = (PFN_cuModuleGetFunction)lantern_dyn_sym(lib, "cuModuleGetFunction");
    api->cuLaunchKernel = (PFN_cuLaunchKernel)lantern_dyn_sym(lib, "cuLaunchKernel");
    api->cuGraphicsGLRegisterImage =
        (PFN_cuGraphicsGLRegisterImage)lantern_dyn_sym(lib, "cuGraphicsGLRegisterImage");
    api->cuGraphicsUnregisterResource =
        (PFN_cuGraphicsUnregisterResource)lantern_dyn_sym(lib, "cuGraphicsUnregisterResource");
    api->cuGraphicsMapResources =
        (PFN_cuGraphicsMapResources)lantern_dyn_sym(lib, "cuGraphicsMapResources");
    api->cuGraphicsUnmapResources =
        (PFN_cuGraphicsUnmapResources)lantern_dyn_sym(lib, "cuGraphicsUnmapResources");
    api->cuGraphicsSubResourceGetMappedArray =
        (PFN_cuGraphicsSubResourceGetMappedArray)lantern_dyn_sym(lib, "cuGraphicsSubResourceGetMappedArray");
    api->cuTexObjectCreate = (PFN_cuTexObjectCreate)lantern_dyn_sym(lib, "cuTexObjectCreate");
    api->cuTexObjectDestroy = (PFN_cuTexObjectDestroy)lantern_dyn_sym(lib, "cuTexObjectDestroy");
    api->cuEventCreate = (PFN_cuEventCreate)lantern_dyn_sym(lib, "cuEventCreate");
    api->cuEventDestroy = (PFN_cuEventDestroy)lantern_dyn_sym(lib, "cuEventDestroy_v2");
    if (!api->cuEventDestroy) api->cuEventDestroy = (PFN_cuEventDestroy)lantern_dyn_sym(lib, "cuEventDestroy");
    api->cuEventRecord = (PFN_cuEventRecord)lantern_dyn_sym(lib, "cuEventRecord");
    api->cuEventSynchronize = (PFN_cuEventSynchronize)lantern_dyn_sym(lib, "cuEventSynchronize");
    api->cuStreamWaitEvent = (PFN_cuStreamWaitEvent)lantern_dyn_sym(lib, "cuStreamWaitEvent");
    api->cuArrayCreate = (PFN_cuArrayCreate)lantern_dyn_sym(lib, "cuArrayCreate_v2");
    if (!api->cuArrayCreate) api->cuArrayCreate = (PFN_cuArrayCreate)lantern_dyn_sym(lib, "cuArrayCreate");
    api->cuArrayDestroy = (PFN_cuArrayDestroy)lantern_dyn_sym(lib, "cuArrayDestroy");

    if (!api->cuInit || !api->cuCtxPushCurrent || !api->cuCtxPopCurrent || !api->cuMemcpy2D ||
        !api->cuStreamSynchronize ||
        !api->cuGraphicsGLRegisterImage || !api->cuGraphicsUnregisterResource ||
        !api->cuGraphicsMapResources || !api->cuGraphicsUnmapResources ||
        !api->cuGraphicsSubResourceGetMappedArray) {
        lantern_dyn_close(lib);
        return -1;
    }
    api->lib = lib;
    return 0;
}

static inline void lantern_cuda_unload(LanternCudaApi* api) {
    if (api && api->lib) {
        lantern_dyn_close(api->lib);
    }
    if (api) {
        memset(api, 0, sizeof(*api));
    }
}

#endif
