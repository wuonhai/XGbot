package ai

import (
	"os"
	"strings"
)

// DeepSeek Anthropic-compatible context and output limits.
const (
	DeepSeekAnthropicContextWindow uint64 = 400_000
	DeepSeekAnthropicMaxTokens     uint64 = 128_000

	OpenAIBaseURL    = "https://api.openai.com/v1"
	AnthropicBaseURL = "https://api.anthropic.com"
)

// DeepSeekAnthropicModel builds a DeepSeek model targeting DeepSeek's Anthropic Messages
// compatible endpoint (https://api.deepseek.com/anthropic) with 400K context, 128K maxTokens,
// and reasoning enabled.
func DeepSeekAnthropicModel(modelID string) Model {
	id := strings.TrimSpace(modelID)
	if id == "" {
		id = DeepSeekAnthropicDefaultModel
	}
	lower := strings.ToLower(id)
	isReasoner := strings.Contains(lower, "reasoner") || strings.Contains(lower, "r1")
	isFlash := strings.Contains(lower, "flash")

	var name string
	switch id {
	case "deepseek-flash":
		name = "DeepSeek V4.1 Flash (Anthropic)"
	case "deepseek-chat":
		name = "DeepSeek Chat (Anthropic)"
	case "deepseek-reasoner":
		name = "DeepSeek Reasoner (Anthropic)"
	default:
		name = id + " (Anthropic)"
	}

	var cost ModelCost
	switch {
	case isReasoner:
		cost = ModelCost{
			Input:      0.55,
			Output:     2.19,
			CacheRead:  0.14,
			CacheWrite: 0.0,
		}
	case isFlash:
		cost = ModelCost{
			Input:      0.30,
			Output:     1.20,
			CacheRead:  0.006,
			CacheWrite: 0.0,
		}
	default:
		cost = ModelCost{
			Input:      0.27,
			Output:     1.10,
			CacheRead:  0.07,
			CacheWrite: 0.0,
		}
	}

	return Model{
		ID:            id,
		Name:          name,
		API:           APIAnthropicMessages,
		Provider:      ProviderDeepSeek,
		BaseURL:       DeepSeekAnthropicBaseURL,
		Reasoning:     true,
		Input:         []string{"text"},
		Cost:          cost,
		ContextWindow: DeepSeekAnthropicContextWindow,
		MaxTokens:     DeepSeekAnthropicMaxTokens,
	}
}

// DefaultDeepSeekAnthropicModel returns the default DeepSeek Anthropic model (deepseek-flash).
func DefaultDeepSeekAnthropicModel() Model {
	return DeepSeekAnthropicModel(DeepSeekAnthropicDefaultModel)
}

// DeepSeekResponsesModel returns a DeepSeek model configured for the OpenAI Responses wire API.
func DeepSeekResponsesModel() Model {
	return Model{
		ID:            DeepSeekAnthropicDefaultModel,
		Name:          "DeepSeek V4.1 Flash (Responses)",
		API:           APIOpenAIResponses,
		Provider:      ProviderDeepSeek,
		BaseURL:       DeepSeekOpenAIBaseURL + "/v1",
		Reasoning:     true,
		Input:         []string{"text"},
		ContextWindow: DeepSeekAnthropicContextWindow,
		MaxTokens:     DeepSeekAnthropicMaxTokens,
		Cost: ModelCost{
			Input:      0.30,
			Output:     1.20,
			CacheRead:  0.006,
			CacheWrite: 0.0,
		},
	}
}

// DeepSeekCompletionsModel returns a DeepSeek model configured for OpenAI Chat Completions.
func DeepSeekCompletionsModel(modelID string) Model {
	id := strings.TrimSpace(modelID)
	if id == "" {
		id = "deepseek-chat"
	}
	lower := strings.ToLower(id)
	switch {
	case strings.Contains(lower, "flash"):
		return Model{
			ID:            id,
			Name:          "DeepSeek V4.1 Flash",
			API:           APIOpenAICompletions,
			Provider:      ProviderDeepSeek,
			BaseURL:       DeepSeekOpenAIBaseURL,
			Reasoning:     true,
			Input:         []string{"text", "image"},
			ContextWindow: 1_000_000,
			MaxTokens:     384_000,
			Cost:          ModelCost{Input: 0.30, Output: 1.20, CacheRead: 0.006},
		}
	case strings.Contains(lower, "reasoner") || strings.Contains(lower, "r1"):
		return Model{
			ID:            id,
			Name:          "DeepSeek Reasoner",
			API:           APIOpenAICompletions,
			Provider:      ProviderDeepSeek,
			BaseURL:       DeepSeekOpenAIBaseURL,
			Reasoning:     true,
			Input:         []string{"text"},
			ContextWindow: 128_000,
			MaxTokens:     64_000,
			Cost:          ModelCost{Input: 0.55, Output: 2.19, CacheRead: 0.14},
		}
	default:
		return Model{
			ID:            id,
			Name:          "DeepSeek Chat",
			API:           APIOpenAICompletions,
			Provider:      ProviderDeepSeek,
			BaseURL:       DeepSeekOpenAIBaseURL,
			Reasoning:     false,
			Input:         []string{"text"},
			ContextWindow: 128_000,
			MaxTokens:     8_192,
			Cost:          ModelCost{Input: 0.27, Output: 1.10, CacheRead: 0.07},
		}
	}
}

// OpenAIModel builds an OpenAI Chat Completions model preset.
func OpenAIModel(modelID string) Model {
	id := strings.TrimSpace(modelID)
	if id == "" {
		id = "gpt-4o"
	}
	switch id {
	case "gpt-4o-mini":
		return Model{
			ID:            "gpt-4o-mini",
			Name:          "GPT-4o mini",
			API:           APIOpenAICompletions,
			Provider:      ProviderOpenAI,
			BaseURL:       OpenAIBaseURL,
			Reasoning:     false,
			Input:         []string{"text", "image"},
			ContextWindow: 128_000,
			MaxTokens:     16_384,
			Cost:          ModelCost{Input: 0.15, Output: 0.60, CacheRead: 0.075},
		}
	case "o3-mini":
		return Model{
			ID:            "o3-mini",
			Name:          "o3-mini",
			API:           APIOpenAICompletions,
			Provider:      ProviderOpenAI,
			BaseURL:       OpenAIBaseURL,
			Reasoning:     true,
			Input:         []string{"text"},
			ContextWindow: 200_000,
			MaxTokens:     100_000,
			Cost:          ModelCost{Input: 1.10, Output: 4.40, CacheRead: 0.55},
		}
	case "gpt-4o":
		return Model{
			ID:            "gpt-4o",
			Name:          "GPT-4o",
			API:           APIOpenAICompletions,
			Provider:      ProviderOpenAI,
			BaseURL:       OpenAIBaseURL,
			Reasoning:     false,
			Input:         []string{"text", "image"},
			ContextWindow: 128_000,
			MaxTokens:     16_384,
			Cost:          ModelCost{Input: 2.50, Output: 10.00, CacheRead: 1.25},
		}
	default:
		lower := strings.ToLower(id)
		isReasoning := strings.HasPrefix(lower, "o1") || strings.HasPrefix(lower, "o3") || strings.HasPrefix(lower, "o4") || strings.HasPrefix(lower, "gpt-5")
		return Model{
			ID:            id,
			Name:          id,
			API:           APIOpenAICompletions,
			Provider:      ProviderOpenAI,
			BaseURL:       OpenAIBaseURL,
			Reasoning:     isReasoning,
			Input:         []string{"text", "image"},
			ContextWindow: 128_000,
			MaxTokens:     16_384,
			Cost:          ModelCost{Input: 2.50, Output: 10.00, CacheRead: 1.25},
		}
	}
}

// OpenAIResponsesModel builds an OpenAI Responses API model preset.
func OpenAIResponsesModel(modelID string) Model {
	m := OpenAIModel(modelID)
	m.API = APIOpenAIResponses
	return m
}

// AnthropicModel builds an Anthropic Messages API model preset.
func AnthropicModel(modelID string) Model {
	id := strings.TrimSpace(modelID)
	if id == "" {
		id = "claude-sonnet-4-6"
	}
	switch id {
	case "claude-sonnet-4-6":
		return Model{
			ID:            "claude-sonnet-4-6",
			Name:          "Claude Sonnet 4.6",
			API:           APIAnthropicMessages,
			Provider:      ProviderAnthropic,
			BaseURL:       AnthropicBaseURL,
			Reasoning:     true,
			Input:         []string{"text", "image"},
			ContextWindow: 1_000_000,
			MaxTokens:     64_000,
			Cost:          ModelCost{Input: 3.0, Output: 15.0, CacheRead: 0.30, CacheWrite: 3.75, CacheWrite1h: 6.0},
		}
	case "claude-opus-4-6":
		return Model{
			ID:            "claude-opus-4-6",
			Name:          "Claude Opus 4.6",
			API:           APIAnthropicMessages,
			Provider:      ProviderAnthropic,
			BaseURL:       AnthropicBaseURL,
			Reasoning:     true,
			Input:         []string{"text", "image"},
			ContextWindow: 1_000_000,
			MaxTokens:     64_000,
			Cost:          ModelCost{Input: 15.0, Output: 75.0, CacheRead: 1.50, CacheWrite: 18.75, CacheWrite1h: 30.0},
		}
	case "claude-opus-4-7":
		return Model{
			ID:            "claude-opus-4-7",
			Name:          "Claude Opus 4.7",
			API:           APIAnthropicMessages,
			Provider:      ProviderAnthropic,
			BaseURL:       AnthropicBaseURL,
			Reasoning:     true,
			Input:         []string{"text", "image"},
			ContextWindow: 1_000_000,
			MaxTokens:     128_000,
			Cost:          ModelCost{Input: 15.0, Output: 75.0, CacheRead: 1.50, CacheWrite: 18.75, CacheWrite1h: 30.0},
		}
	case "claude-haiku-4-5":
		return Model{
			ID:            "claude-haiku-4-5",
			Name:          "Claude Haiku 4.5",
			API:           APIAnthropicMessages,
			Provider:      ProviderAnthropic,
			BaseURL:       AnthropicBaseURL,
			Reasoning:     true,
			Input:         []string{"text", "image"},
			ContextWindow: 200_000,
			MaxTokens:     64_000,
			Cost:          ModelCost{Input: 1.0, Output: 5.0, CacheRead: 0.10, CacheWrite: 1.25, CacheWrite1h: 2.0},
		}
	default:
		return Model{
			ID:            id,
			Name:          id,
			API:           APIAnthropicMessages,
			Provider:      ProviderAnthropic,
			BaseURL:       AnthropicBaseURL,
			Reasoning:     true,
			Input:         []string{"text", "image"},
			ContextWindow: 200_000,
			MaxTokens:     64_000,
			Cost:          ModelCost{Input: 3.0, Output: 15.0, CacheRead: 0.30, CacheWrite: 3.75, CacheWrite1h: 6.0},
		}
	}
}

// BuiltinModels returns the built-in catalog across DeepSeek, OpenAI, and Anthropic.
func BuiltinModels() []Model {
	return []Model{
		DefaultDeepSeekAnthropicModel(),
		DeepSeekAnthropicModel("deepseek-reasoner"),
		DeepSeekAnthropicModel("deepseek-chat"),
		DeepSeekCompletionsModel("deepseek-chat"),
		DeepSeekCompletionsModel("deepseek-reasoner"),
		DeepSeekCompletionsModel("deepseek-flash"),
		DeepSeekResponsesModel(),
		OpenAIModel("gpt-4o"),
		OpenAIModel("gpt-4o-mini"),
		OpenAIModel("o3-mini"),
		OpenAIResponsesModel("gpt-4o"),
		AnthropicModel("claude-sonnet-4-6"),
		AnthropicModel("claude-opus-4-6"),
		AnthropicModel("claude-opus-4-7"),
		AnthropicModel("claude-haiku-4-5"),
	}
}

// FindModel looks up a built-in model by provider and ID.
func FindModel(provider, id string) (Model, bool) {
	p := strings.ToLower(strings.TrimSpace(provider))
	for _, m := range BuiltinModels() {
		if strings.ToLower(m.Provider) == p && m.ID == id {
			return m, true
		}
	}
	return Model{}, false
}

// GetEnvAPIKey resolves an API key for the given provider from environment variables.
func GetEnvAPIKey(provider string) string {
	var vars []string
	switch strings.ToLower(strings.TrimSpace(provider)) {
	case ProviderDeepSeek:
		vars = []string{"DEEPSEEK_API_KEY"}
	case ProviderOpenAI:
		vars = []string{"OPENAI_API_KEY"}
	case ProviderAnthropic:
		vars = []string{"ANTHROPIC_OAUTH_TOKEN", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"}
	case "openrouter":
		vars = []string{"OPENROUTER_API_KEY"}
	case "azure", "azure-openai":
		vars = []string{"AZURE_OPENAI_API_KEY"}
	case "google", "gemini":
		vars = []string{"GEMINI_API_KEY"}
	case "google-vertex":
		vars = []string{"GOOGLE_CLOUD_API_KEY"}
	case "groq":
		vars = []string{"GROQ_API_KEY"}
	case "xai":
		vars = []string{"XAI_API_KEY"}
	case "mistral":
		vars = []string{"MISTRAL_API_KEY"}
	case "together":
		vars = []string{"TOGETHER_API_KEY"}
	case "fireworks":
		vars = []string{"FIREWORKS_API_KEY"}
	case "moonshotai", "moonshotai-cn":
		vars = []string{"MOONSHOT_API_KEY"}
	case "zai":
		vars = []string{"ZAI_API_KEY"}
	case "minimax":
		vars = []string{"MINIMAX_API_KEY"}
	case "github-copilot":
		vars = []string{"COPILOT_GITHUB_TOKEN"}
	case "huggingface":
		vars = []string{"HF_TOKEN"}
	default:
		return ""
	}
	for _, k := range vars {
		if v := strings.TrimSpace(os.Getenv(k)); v != "" {
			return v
		}
	}
	return ""
}

// CalculateCost computes USD usage cost from model pricing (supporting prompt-length cost tiers
// and 1-hour cache write pricing) and updates u.Cost in place.
func CalculateCost(model Model, u *Usage) UsageCost {
	if u == nil {
		return UsageCost{}
	}

	promptTokens := u.Input + u.CacheRead + u.CacheWrite
	inputRate := model.Cost.Input
	outputRate := model.Cost.Output
	cacheReadRate := model.Cost.CacheRead
	cacheWriteRate := model.Cost.CacheWrite
	cacheWrite1hRate := model.Cost.CacheWrite1h

	var matchedMin uint64
	matched := false
	for _, tier := range model.Cost.Tiers {
		if promptTokens >= tier.MinPromptTokens && (!matched || tier.MinPromptTokens > matchedMin) {
			inputRate = tier.Input
			outputRate = tier.Output
			cacheReadRate = tier.CacheRead
			cacheWriteRate = tier.CacheWrite
			cacheWrite1hRate = tier.CacheWrite1h
			matchedMin = tier.MinPromptTokens
			matched = true
		}
	}

	longWrite := u.CacheWrite1h
	var shortWrite uint64
	if u.CacheWrite >= longWrite {
		shortWrite = u.CacheWrite - longWrite
	}

	if cacheWrite1hRate <= 0 {
		cacheWrite1hRate = inputRate * 2.0
	}

	fromProvider := false
	cost := UsageCost{
		Input:             (inputRate / 1_000_000.0) * float64(u.Input),
		Output:            (outputRate / 1_000_000.0) * float64(u.Output),
		CacheRead:         (cacheReadRate / 1_000_000.0) * float64(u.CacheRead),
		CacheWrite:        (cacheWriteRate*float64(shortWrite) + cacheWrite1hRate*float64(longWrite)) / 1_000_000.0,
		TotalFromProvider: &fromProvider,
	}
	cost.Total = cost.Input + cost.Output + cost.CacheRead + cost.CacheWrite
	u.Cost = cost
	return cost
}
