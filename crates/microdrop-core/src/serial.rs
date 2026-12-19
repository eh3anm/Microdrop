//! Cross-platform UART / USB-to-TTL [`Transport`] implementation backed by `serialport`.

use std::io::ErrorKind;
use std::time::Duration;

use serialport::{ClearBuffer, SerialPort};

use crate::error::{MicrodropError, Result};
use crate::transport::{SerialConfig, Transport, TransportInfo, TransportKind};

/// Physical serial port transport (USB-to-TTL, Arduino USB-CDC, FTDI, CH340, CP2102, etc.).
pub struct SerialTransport {
    info: TransportInfo,
    config: SerialConfig,
    port: Option<Box<dyn SerialPort>>,
}

impl SerialTransport {
    /// Creates a new (initially closed) [`SerialTransport`] targeting `port_name` with `config`.
    pub fn new(port_name: impl Into<String>, config: SerialConfig) -> Self {
        let port_name = port_name.into();
        let info = TransportInfo::new(
            port_name.clone(),
            format!("Serial Port ({port_name} @ {} baud)", config.baud_rate),
            TransportKind::Serial,
        );
        Self {
            info,
            config,
            port: None,
        }
    }

    /// Creates a [`SerialTransport`] and immediately opens the underlying serial port.
    pub fn open_port(port_name: impl Into<String>, config: SerialConfig) -> Result<Self> {
        let mut transport = Self::new(port_name, config);
        transport.open()?;
        Ok(transport)
    }

    /// Returns the configured serial parameters.
    pub fn config(&self) -> SerialConfig {
        self.config
    }

    fn port_mut(&mut self) -> Result<&mut dyn SerialPort> {
        match self.port.as_deref_mut() {
            Some(port) => Ok(port),
            None => Err(MicrodropError::Transport {
                message: format!("serial port '{}' is not open", self.info.id),
            }),
        }
    }
}

impl Transport for SerialTransport {
    fn info(&self) -> &TransportInfo {
        &self.info
    }

    fn open(&mut self) -> Result<()> {
        if self.port.is_some() {
            return Ok(());
        }

        let port = serialport::new(&self.info.id, self.config.baud_rate)
            .timeout(self.config.timeout)
            .open()
            .map_err(|err| MicrodropError::Transport {
                message: format!("failed to open serial port '{}': {err}", self.info.id),
            })?;

        self.port = Some(port);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.port = None;
        Ok(())
    }

    fn is_open(&self) -> bool {
        self.port.is_some()
    }

    fn write(&mut self, data: &[u8]) -> Result<usize> {
        let timeout_ms = self.config.timeout.as_millis() as u64;
        let port = self.port_mut()?;
        port.write(data).map_err(|err| {
            if err.kind() == ErrorKind::TimedOut {
                MicrodropError::Timeout {
                    operation: "serial write".to_string(),
                    timeout_ms,
                }
            } else {
                MicrodropError::Io(err)
            }
        })
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let timeout_ms = self.config.timeout.as_millis() as u64;
        let port = self.port_mut()?;
        port.read(buf).map_err(|err| {
            if err.kind() == ErrorKind::TimedOut {
                MicrodropError::Timeout {
                    operation: "serial read".to_string(),
                    timeout_ms,
                }
            } else {
                MicrodropError::Io(err)
            }
        })
    }

    fn flush(&mut self) -> Result<()> {
        let port = self.port_mut()?;
        port.flush().map_err(MicrodropError::Io)
    }

    fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
        self.config.timeout = timeout;
        if let Some(port) = self.port.as_deref_mut() {
            port.set_timeout(timeout)
                .map_err(|err| MicrodropError::Transport {
                    message: format!("failed to update serial timeout: {err}"),
                })?;
        }
        Ok(())
    }

    fn timeout(&self) -> Duration {
        self.config.timeout
    }

    fn set_dtr(&mut self, level: bool) -> Result<()> {
        let port = self.port_mut()?;
        port.write_data_terminal_ready(level)
            .map_err(|err| MicrodropError::Transport {
                message: format!("failed to set DTR={level}: {err}"),
            })
    }

    fn set_rts(&mut self, level: bool) -> Result<()> {
        let port = self.port_mut()?;
        port.write_request_to_send(level)
            .map_err(|err| MicrodropError::Transport {
                message: format!("failed to set RTS={level}: {err}"),
            })
    }

    fn purge(&mut self) -> Result<()> {
        let port = self.port_mut()?;
        port.clear(ClearBuffer::All)
            .map_err(|err| MicrodropError::Transport {
                message: format!("failed to purge serial buffers: {err}"),
            })
    }
}
