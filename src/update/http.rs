//! WinHTTP 抓取与中文错误映射：元数据走 `fetch_url`，安装包走流式 `fetch_to_file`（支持逐块取消）。

use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows::Win32::Networking::WinHttp::*;
use windows::core::{PCWSTR, w};

use crate::config::{APP_TITLE, HTTP_READ_CHUNK_BYTES, HTTP_TIMEOUT_MS};
use crate::util::{to_wide, win32_code_from_hresult};

const HTTP_OK: u32 = 200;

struct WinHttpHandles {
    h_request: *mut std::ffi::c_void,
    h_connect: *mut std::ffi::c_void,
    h_session: *mut std::ffi::c_void,
}

impl Drop for WinHttpHandles {
    fn drop(&mut self) {
        // SAFETY: 三个字段非空即为已移入本结构体的 WinHttpOpen/Connect/OpenRequest 成功句柄，
        // 本结构体是唯一持有者；Drop 只执行一次，空指针跳过，非空者各以 WinHttpCloseHandle 配对释放一次。
        unsafe {
            if !self.h_request.is_null() {
                let _ = WinHttpCloseHandle(self.h_request);
            }
            if !self.h_connect.is_null() {
                let _ = WinHttpCloseHandle(self.h_connect);
            }
            if !self.h_session.is_null() {
                let _ = WinHttpCloseHandle(self.h_session);
            }
        }
    }
}

fn friendly_error(op: &str, err: windows::core::Error) -> String {
    let hresult = err.code().0 as u32;
    let detail = match win32_code_from_hresult(hresult) {
        Some(ERROR_WINHTTP_TIMEOUT) => "连接超时 (ERROR_WINHTTP_TIMEOUT)".to_string(),
        Some(ERROR_WINHTTP_NAME_NOT_RESOLVED) => {
            "域名解析失败 (ERROR_WINHTTP_NAME_NOT_RESOLVED)".to_string()
        }
        Some(ERROR_WINHTTP_CANNOT_CONNECT) => {
            "无法连接到服务器 (ERROR_WINHTTP_CANNOT_CONNECT)".to_string()
        }
        Some(ERROR_WINHTTP_CONNECTION_ERROR) => {
            "连接异常终止 (ERROR_WINHTTP_CONNECTION_ERROR)".to_string()
        }
        Some(ERROR_WINHTTP_SECURE_FAILURE) => "安全连接失败 (SSL/TLS 证书校验失败)".to_string(),
        Some(code) if code == ERROR_ACCESS_DENIED.0 => "拒绝访问 (ACCESS_DENIED)".to_string(),
        _ => format!("系统错误码: 0x{hresult:08X}"),
    };
    format!("{op}失败: {detail}")
}

/// 已验证 200 的 GET 响应：建连到验状态码的唯一实现是 `open`，上限约束与分块读取的唯一实现是
/// `for_each_chunk`，两抓取函数只提供消费闭包。按值收 `self` 表示响应流是一次性消费。
struct HttpGet {
    handles: WinHttpHandles,
}

impl HttpGet {
    fn open(host: &str, path: &str) -> Result<Self, String> {
        let agent = to_wide(APP_TITLE);
        let host_wide = to_wide(host);
        let path_wide = to_wide(path);

        let mut handles = WinHttpHandles {
            h_request: std::ptr::null_mut(),
            h_connect: std::ptr::null_mut(),
            h_session: std::ptr::null_mut(),
        };

        // SAFETY: agent 为 NUL 终止宽字符串；失败返回 null。
        handles.h_session = unsafe {
            WinHttpOpen(
                Some(&PCWSTR(agent.as_ptr())),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                None,
                None,
                0,
            )
        };
        if handles.h_session.is_null() {
            return Err(friendly_error(
                "初始化网络库",
                windows::core::Error::from_thread(),
            ));
        }

        // 超时设置失败直接早退，防止退回 WinHTTP 默认超时。
        unsafe {
            WinHttpSetTimeouts(
                handles.h_session,
                HTTP_TIMEOUT_MS,
                HTTP_TIMEOUT_MS,
                HTTP_TIMEOUT_MS,
                HTTP_TIMEOUT_MS,
            )
            .map_err(|e| friendly_error("设置网络超时", e))?;
        }

        let port = INTERNET_DEFAULT_HTTPS_PORT;

        // SAFETY: h_session 有效；host_wide 为 NUL 终止宽字符串；失败返回 null。
        handles.h_connect =
            unsafe { WinHttpConnect(handles.h_session, PCWSTR(host_wide.as_ptr()), port, 0) };
        if handles.h_connect.is_null() {
            return Err(friendly_error(
                "建立网络连接",
                windows::core::Error::from_thread(),
            ));
        }

        // SAFETY: h_connect 有效；path_wide 为 NUL 终止宽字符串；其余取安全默认值。
        handles.h_request = unsafe {
            WinHttpOpenRequest(
                handles.h_connect,
                w!("GET"),
                PCWSTR(path_wide.as_ptr()),
                None,
                None,
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        };
        if handles.h_request.is_null() {
            return Err(friendly_error(
                "创建网络请求",
                windows::core::Error::from_thread(),
            ));
        }

        // SAFETY: h_request 有效；GET 无附加缓冲区；响应缓冲由 API 内部分配。
        unsafe {
            WinHttpSendRequest(handles.h_request, None, Some(std::ptr::null()), 0, 0, 0)
                .map_err(|e| friendly_error("发送网络请求", e))?;
        }
        unsafe {
            WinHttpReceiveResponse(handles.h_request, std::ptr::null_mut())
                .map_err(|e| friendly_error("接收网络响应", e))?;
        }

        let mut status_code: u32 = 0;
        let mut status_code_size = std::mem::size_of::<u32>() as u32;

        // SAFETY: h_request 有效；&mut status_code 提供有效的 u32 缓冲区。
        unsafe {
            WinHttpQueryHeaders(
                handles.h_request,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                None,
                Some(&mut status_code as *mut u32 as *mut _),
                &mut status_code_size,
                std::ptr::null_mut(),
            )
            .map_err(|e| friendly_error("获取响应状态码", e))?;
        }

        if status_code != HTTP_OK {
            return Err(format!("HTTP 状态码错误: {status_code}"));
        }

        Ok(Self { handles })
    }

    fn for_each_chunk<E: From<String>>(
        self,
        max_response_bytes: usize,
        mut on_chunk: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut buf = vec![0u8; HTTP_READ_CHUNK_BYTES];
        let mut total: usize = 0;
        loop {
            let mut available: u32 = 0;

            // SAFETY: h_request 有效；&mut available 是有效的 u32 输出参数。
            unsafe {
                WinHttpQueryDataAvailable(self.handles.h_request, &mut available)
                    .map_err(|e| friendly_error("查询响应数据大小", e))?;
            }

            if available == 0 {
                break;
            }

            let remaining = max_response_bytes.saturating_sub(total);
            if remaining == 0 {
                return Err(format!("响应数据超过大小上限 ({max_response_bytes} 字节)").into());
            }
            let chunk_len = (available as usize)
                .min(HTTP_READ_CHUNK_BYTES)
                .min(remaining);
            let mut read: u32 = 0;

            // SAFETY: h_request 有效；buf 前 chunk_len 字节可写（chunk_len <= buf.len()）。
            unsafe {
                WinHttpReadData(
                    self.handles.h_request,
                    buf.as_mut_ptr() as *mut _,
                    chunk_len as u32,
                    &mut read,
                )
                .map_err(|e| friendly_error("读取响应数据", e))?;
            }

            let read = read as usize;
            if read == 0 {
                break;
            }
            if read > chunk_len {
                return Err("WinHTTP 返回了超过目标缓冲区的读取长度".to_string().into());
            }
            on_chunk(&buf[..read])?;
            total += read;
        }

        Ok(())
    }
}

pub(super) fn fetch_url(
    host: &str,
    path: &str,
    max_response_bytes: usize,
) -> Result<Vec<u8>, String> {
    let conn = HttpGet::open(host, path)?;
    let mut response = Vec::new();
    {
        let collect = |data: &[u8]| -> Result<(), String> {
            response.extend_from_slice(data);
            Ok(())
        };
        conn.for_each_chunk(max_response_bytes, collect)?;
    }

    Ok(response)
}

/// 流式下载安装包（边读边写，按实际读取累计字节上限）；信任裁决见 `installer::fetch_verified_installer`。
/// 调用方须按变体分流：`Download` 可回落代理，`Local` 直接中止，`Cancelled` 静默放弃。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FetchFileError {
    Download(String),
    Local(String),
    Cancelled,
}

impl From<String> for FetchFileError {
    fn from(msg: String) -> Self {
        Self::Download(msg)
    }
}

/// `should_continue` 每个数据块检查一次，返回 false 立即以 `Cancelled` 终止。
pub(super) fn fetch_to_file(
    host: &str,
    path: &str,
    max_response_bytes: usize,
    file: &mut std::fs::File,
    should_continue: impl Fn() -> bool,
) -> Result<(), FetchFileError> {
    use std::io::Write;

    let conn = HttpGet::open(host, path).map_err(FetchFileError::Download)?;
    {
        let consume = |data: &[u8]| -> Result<(), FetchFileError> {
            if !should_continue() {
                return Err(FetchFileError::Cancelled);
            }
            file.write_all(data)
                .map_err(|e| FetchFileError::Local(format!("写入安装包文件失败: {e}")))?;
            Ok(())
        };
        conn.for_each_chunk(max_response_bytes, consume)?;
    }

    file.flush()
        .map_err(|e| FetchFileError::Local(format!("写入安装包文件失败: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_winhttp_error_code_mapping() {
        let cannot_connect = 0x8007_0000 | ERROR_WINHTTP_CANNOT_CONNECT;
        let connection_error = 0x8007_0000 | ERROR_WINHTTP_CONNECTION_ERROR;

        assert_eq!(
            win32_code_from_hresult(cannot_connect),
            Some(ERROR_WINHTTP_CANNOT_CONNECT)
        );
        assert_eq!(
            win32_code_from_hresult(connection_error),
            Some(ERROR_WINHTTP_CONNECTION_ERROR)
        );
        assert_eq!(win32_code_from_hresult(0x8000_4005), None);
    }
}
