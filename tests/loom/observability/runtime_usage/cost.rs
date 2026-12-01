    #[test]
    fn test_pricing_card_matching() {
        assert!(Pricing::active().rates("gemini-4-neon").is_some());
        assert!(Pricing::active().rates("google/gemini-4-neon").is_some());
        assert!(Pricing::active().rates("gemini-3.5-flash").is_some());
        assert!(Pricing::active().rates("gemini-4-neon-medium").is_some());
        assert!(Pricing::active().rates("google/gemini-4-neon-medium").is_some());
        assert!(Pricing::active().rates("gemini-4-neon-low").is_some());
        assert!(Pricing::active().rates("google/gemini-4-neon-low").is_some());
        assert!(Pricing::active().rates("gemini-4-neon-high").is_some());
        assert!(Pricing::active().rates("google/gemini-4-neon-high").is_some());
        assert!(Pricing::active().rates("gemini-4-neon-xhigh").is_some());
        assert!(Pricing::active().rates("google/gemini-4-neon-xhigh").is_some());
    }