pub type Result<T> = std::result::Result<T, Error>;

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
	#[error("depth budget of {limit} exceeded")]
	DepthBudget { limit: u32 },
	#[error("alloc budget of {limit} bytes exceeded")]
	AllocBudget { limit: u32 },
	#[error("stopped by the host")]
	Stopped,
	#[error("original render throws here")]
	Throw,
}
